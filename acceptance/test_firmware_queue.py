"""Trace scheduled firmware jobs through fake Tachyon devices."""

import socket
import sys
import time
from contextlib import contextmanager
from datetime import datetime, timedelta, timezone
from urllib.parse import urlsplit

import pytest

from .auth import complete_setup, login
from .fakes import serve_fake_devices
from .fakes.tachyon_firmware import BOOTBANK, REBOOT, UPDATE, firmware_handler
from .firmware_support import FirmwareClock, loopback_address, offline_firmware_target


AP = "192.0.2.1"
SWITCH = "192.0.2.2"
CPE = "192.0.2.3"
PARENT = "192.0.2.4"
VERSION = "1.12.3.55002"
RADIO_IMAGE = "tna-30x-1.12.3-r55002-20200101-x.bin"
SWITCH_IMAGE = "tns-100-1.12.3-r55002-20200101-x.bin"
MULTI_DEVICE = pytest.mark.skipif(sys.platform == "darwin", reason="Requires multiple loopback IPs.")


@contextmanager
def fleet(target, password, handlers, *, clock=None):
    with (
        serve_fake_devices({loopback_address(ip): handler for ip, handler in handlers.items()}),
        offline_firmware_target(target, handlers, clock=clock) as launch,
        launch.start() as manager,
        manager.client() as client,
    ):
        complete_setup(client, password)
        login(client, "admin", password)
        yield client


def add_device(client, ip, role="ap"):
    route = "/api/aps" if role == "ap" else "/api/switches"
    assert client.post(route, data={
        "ip": ip, "username": "admin", "password": "fake-password",
    }).status_code == 200


def upload(client, filename, content=b"offline test image"):
    assert client.post("/api/upload-firmware", files={"file": (filename, content)}).status_code == 200


def save_settings(client, **settings):
    response = client.post("/api/settings/save", json=settings, timeout=10)
    assert response.status_code == 200


def configure_schedule(client, now, **settings):
    save_settings(client, **{
        "timezone": "UTC", "schedule_enabled": "false",
        "schedule_days": "mon,tue,wed,thu,fri,sat,sun",
        "schedule_start_hour": str(now.hour), "schedule_end_hour": str((now.hour + 3) % 24),
        "weather_check_enabled": "false", "temperature_unit": "c",
        "firmware_canary_hold_days": "6", "firmware_window_ramp_minutes": "[120,120]",
        "selected_firmware_30x": RADIO_IMAGE, **settings,
    })


class ScheduledTimingUnavailable(AssertionError):
    pass


SCHEDULED_TIMING_BUG = pytest.mark.known_bug(
    reason="Python checks target timing before the scheduled device model is set.",
    issue="https://github.com/sixtyops/manager/issues/1098",
    raises=ScheduledTimingUnavailable,
)


def run_schedule(client, timeout=20):
    assert client.get("/api/job-history").raise_for_status().json()["total"] == 0
    save_settings(client, schedule_enabled="true")
    deadline = time.monotonic() + timeout
    while time.monotonic() < deadline:
        jobs = client.get("/api/job-history").raise_for_status().json()["jobs"]
        if jobs:
            job, = jobs
            job_id = job["job_id"]
            assert job_id
            return completed_job(client, job_id)
        time.sleep(0.1)
    pytest.fail(f"Scheduled firmware job did not reach history within {timeout} seconds.")


def completed_job(client, job_id, timeout=20):
    deadline = time.monotonic() + timeout
    while time.monotonic() < deadline:
        job = client.get(f"/api/job/{job_id}").raise_for_status().json()
        if job["status"] == "completed":
            return job["devices"]
        time.sleep(0.1)
    pytest.fail(f"Firmware job did not complete within {timeout} seconds.")


def writes(requests):
    return [event for event in requests if event[1] != "GET"]


def check_scheduled_start(devices, requests, expected_ips):
    assert set(devices) == set(expected_ips)
    if any(row["deferral_reason"] == "timing_unavailable" for row in devices.values()):
        for row in devices.values():
            assert (row["status"], row["deferral_reason"], row["error"]) == (
                "pending", "timing_unavailable", None,
            )
            assert row["new_version"] is None
        assert writes(requests) == []
        raise ScheduledTimingUnavailable("Scheduled job deferred before its first write.")


def check_bank_read(requests, ip, before=None):
    install = requests.index((ip, "POST", UPDATE, None))
    end = requests.index((before, "POST", REBOOT, None)) if before else len(requests)
    assert (ip, "GET", BOOTBANK, ((2, VERSION), (1, "1.0.0"))) in requests[install + 1:end]


def test_firmware_proxy_closes_stalled_tls_tunnel(target):
    with socket.socket() as connection:
        connection.settimeout(2)
        with offline_firmware_target(target, []) as launch:
            proxy = urlsplit(launch.start_command[1].split("=", 1)[1])
            connection.connect((proxy.hostname, proxy.port))
            connection.sendall(b"CONNECT timeapi.io:443 HTTP/1.1\r\nHost: timeapi.io:443\r\n\r\n")
            with connection.makefile("rb") as response:
                assert response.readline().split()[1] == b"200"
                assert response.readline() == b"\r\n"
        assert connection.recv(1) == b""


@SCHEDULED_TIMING_BUG
@pytest.mark.timeout(225)
def test_fw03_scheduled_uploads_are_serial_and_use_one_bank(target, admin_password):
    first_ap, second_ap = "192.0.2.9", "192.0.2.10"
    requests = []
    clock = FirmwareClock(target, datetime(2026, 1, 12, 10, 5, tzinfo=timezone.utc),
                          freeze_python=True)
    handlers = {
        second_ap: firmware_handler(second_ap, requests),
        SWITCH: firmware_handler(SWITCH, requests, model="TNS-100"),
        CPE: firmware_handler(CPE, requests),
        PARENT: firmware_handler(PARENT, requests, version=VERSION, peer=CPE),
        first_ap: firmware_handler(first_ap, requests),
    }
    with (
        offline_firmware_target(target, (), clock=clock, device_handlers=handlers) as launch,
        launch.start() as manager,
        manager.client() as client,
    ):
        complete_setup(client, admin_password)
        login(client, "admin", admin_password)
        add_device(client, PARENT)
        add_device(client, second_ap)
        add_device(client, SWITCH, "switch")
        add_device(client, first_ap)
        upload(client, RADIO_IMAGE)
        upload(client, SWITCH_IMAGE, b"offline switch image")
        configure_schedule(
            client, clock.now(), selected_firmware_tns100=SWITCH_IMAGE,
            bank_mode="both",
        )
        reported = client.get("/api/time").raise_for_status().json()
        assert datetime.fromisoformat(reported["iso"]) == clock.now()
        preview = client.get("/api/scheduler/preview").raise_for_status().json()
        assert [(row["ip"], row["role"], row["needs_update"]) for row in preview["devices"]] == [
            (CPE, "cpe", True), (PARENT, "ap", False), (first_ap, "ap", True),
            (second_ap, "ap", True), (SWITCH, "switch", True),
        ]
        assert preview["schedule_enabled"] is False
        devices = run_schedule(client, timeout=200)
        history = client.get("/api/job-history").raise_for_status().json()
        summary, = history["jobs"]
        assert history["total"] == 1
        job = client.get(f"/api/job/{summary['job_id']}").raise_for_status().json()
        assert job["job_id"] == summary["job_id"]
        assert job["bank_mode"] == "one"
        assert job["firmware_names"]["tna-30x"] == RADIO_IMAGE
        assert job["firmware_names"]["tns-100"] == SWITCH_IMAGE
        assert job["ap_cpe_map"] == {PARENT: [CPE]}
        assert job["device_roles"] == {CPE: "cpe", first_ap: "ap", second_ap: "ap", SWITCH: "switch"}
        assert devices[CPE]["parent_ap"] == PARENT
        queue = (CPE, first_ap, second_ap, SWITCH)
        check_scheduled_start(devices, requests, queue)
        assert {ip: (row["status"], row["new_version"]) for ip, row in devices.items()} == {
            ip: ("success", VERSION) for ip in queue
        }
        assert writes(requests) == [
            (ip, method, path, detail) for ip, image in zip(
                queue, (RADIO_IMAGE, RADIO_IMAGE, RADIO_IMAGE, SWITCH_IMAGE),
            )
            for method, path, detail in (
                ("POST", REBOOT, None), ("PUT", UPDATE, image), ("POST", UPDATE, None),
            )
        ]
        for ip, next_ip in zip(queue, queue[1:]):
            check_bank_read(requests, ip, before=next_ip)
        check_bank_read(requests, SWITCH)


@pytest.mark.parametrize("reject", [False, True], ids=["single-bank", "failed-upload"])
def test_manual_switch_flash_records_result(target, admin_password, reject):
    requests = []
    handlers = {AP: firmware_handler(AP, requests, model="TNS-100", reject_upload=lambda: reject)}
    with fleet(target, admin_password, handlers) as client:
        add_device(client, AP, "switch")
        upload(client, RADIO_IMAGE)
        upload(client, SWITCH_IMAGE)
        assert client.put("/api/settings", json={"timezone": "UTC"}).status_code == 200
        started = client.post("/api/update-device", data={
            "ip": AP, "firmware_file": RADIO_IMAGE, "firmware_file_tns100": SWITCH_IMAGE,
        }).raise_for_status().json()
        result = completed_job(client, started["job_id"])[AP]
        expected = [(AP, "POST", REBOOT, None), (AP, "PUT", UPDATE, SWITCH_IMAGE)]
        if reject:
            assert result["status"] == "failed"
            stops = client.get("/api/firmware-window-stops").raise_for_status().json()
            assert [stop["device_ip"] for stop in stops] == [AP]
            refusal = client.post("/api/update-device", data={
                "ip": AP, "firmware_file": RADIO_IMAGE, "firmware_file_tns100": SWITCH_IMAGE,
            })
            assert refusal.status_code == 409
        else:
            assert result["status"] == "success", result["progress_message"]
            expected.append((AP, "POST", UPDATE, None))
            check_bank_read(requests, AP)
        assert writes(requests) == expected


@MULTI_DEVICE
@SCHEDULED_TIMING_BUG
def test_cutoff_allows_active_recovery_but_blocks_another_start(target, admin_password):
    requests = []
    start = datetime.now(timezone.utc).replace(hour=10, minute=5, second=0, microsecond=0)
    clock = FirmwareClock(target, start)

    def expire_cutoff():
        clock.advance(timedelta(minutes=121))

    handlers = {
        AP: firmware_handler(AP, requests, model="TNS-100", on_upload=expire_cutoff),
        SWITCH: firmware_handler(SWITCH, requests, model="TNS-100"),
    }
    with fleet(target, admin_password, handlers, clock=clock) as client:
        add_device(client, AP, "switch")
        add_device(client, SWITCH, "switch")
        upload(client, RADIO_IMAGE)
        upload(client, SWITCH_IMAGE)
        configure_schedule(client, clock.now(), selected_firmware_tns100=SWITCH_IMAGE)
        devices = run_schedule(client)
        check_scheduled_start(devices, requests, (AP, SWITCH))
        assert devices[AP]["status"] == "success"
        assert devices[SWITCH]["status"] == "pending"
        assert devices[SWITCH]["deferral_reason"] == "cutoff_reached"
        assert writes(requests) == [
            (AP, "POST", REBOOT, None), (AP, "PUT", UPDATE, SWITCH_IMAGE),
            (AP, "POST", UPDATE, None),
        ]
        check_bank_read(requests, AP)
