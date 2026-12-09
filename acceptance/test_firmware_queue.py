"""Trace scheduled firmware jobs through fake Tachyon devices."""

import sqlite3
import sys
import time
from contextlib import contextmanager
from datetime import datetime, timezone
from zoneinfo import ZoneInfo

import pytest

from .auth import complete_setup, login
from .fakes import serve_fake_devices
from .fakes.firmware_network import loopback_address, offline_firmware_target
from .fakes.tachyon_firmware import BOOTBANK, REBOOT, UPDATE, firmware_handler


AP = "192.0.2.1"
SWITCH = "192.0.2.2"
CPE = "192.0.2.3"
PARENT = "192.0.2.4"
VERSION = "1.12.3.55002"
RADIO_IMAGE = "tna-30x-1.12.3-r55002-20200101-x.bin"
SWITCH_IMAGE = "tns-100-1.12.3-r55002-20200101-x.bin"
MULTI_DEVICE = pytest.mark.skipif(sys.platform == "darwin", reason="Requires multiple loopback IPs.")


@contextmanager
def fleet(target, password, handlers):
    with (
        serve_fake_devices({loopback_address(ip): handler for ip, handler in handlers.items()}),
        offline_firmware_target(target, handlers) as launch,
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


def save_schedule(client, *, zone="UTC", **settings):
    now = datetime.now(ZoneInfo(zone))
    response = client.post("/api/settings/save", json={
        "timezone": zone, "schedule_enabled": "true",
        "schedule_days": "mon,tue,wed,thu,fri,sat,sun",
        "schedule_start_hour": str(now.hour), "schedule_end_hour": str((now.hour + 3) % 24),
        "weather_check_enabled": "false", "temperature_unit": "c",
        "firmware_canary_hold_days": "6", "firmware_window_ramp_minutes": "[120,120]",
        "selected_firmware_30x": RADIO_IMAGE, **settings,
    }, timeout=10)
    assert response.status_code == 200, response.text


class ScheduledTimingUnavailable(AssertionError):
    pass


SCHEDULED_TIMING_BUG = pytest.mark.known_bug(
    reason="Python checks target timing before the scheduled device model is set.",
    issue="https://github.com/sixtyops/manager/issues/1098",
    raises=ScheduledTimingUnavailable,
)


def scheduled_job(client):
    status = client.get("/api/scheduler/status").raise_for_status().json()
    assert status["current_job_id"], (status["state"], status["block_reason"])
    return status["current_job_id"]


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


def check_scheduled_start(devices, requests):
    if any(row["deferral_reason"] == "timing_unavailable" for row in devices.values()):
        assert writes(requests) == []
        raise ScheduledTimingUnavailable("Scheduled job deferred before its first write.")


@MULTI_DEVICE
@SCHEDULED_TIMING_BUG
@pytest.mark.timeout(225)
def test_fw03_scheduled_uploads_are_serial_and_use_one_bank(target, admin_password):
    requests = []
    handlers = {
        AP: firmware_handler(AP, requests),
        SWITCH: firmware_handler(SWITCH, requests, model="TNS-100"),
        CPE: firmware_handler(CPE, requests),
        PARENT: firmware_handler(PARENT, requests, version=VERSION, peer=CPE),
    }
    with fleet(target, admin_password, handlers) as client:
        add_device(client, PARENT)
        add_device(client, AP)
        add_device(client, SWITCH, "switch")
        upload(client, RADIO_IMAGE)
        upload(client, SWITCH_IMAGE)
        save_schedule(client, selected_firmware_tns100=SWITCH_IMAGE, bank_mode="both")
        preview = client.get("/api/scheduler/preview").raise_for_status().json()
        assert [(row["ip"], row["role"]) for row in preview["devices"] if row["needs_update"]] == [
            (CPE, "cpe"), (AP, "ap"), (SWITCH, "switch"),
        ]
        devices = completed_job(client, scheduled_job(client), timeout=215)
        check_scheduled_start(devices, requests)
        assert {ip: row["status"] for ip, row in devices.items()} == {
            CPE: "success", AP: "success", SWITCH: "success",
        }
        assert writes(requests) == [
            (ip, method, path, detail)
            for ip, image in ((CPE, RADIO_IMAGE), (AP, RADIO_IMAGE), (SWITCH, SWITCH_IMAGE))
            for method, path, detail in (
                ("POST", REBOOT, None), ("PUT", UPDATE, image), ("POST", UPDATE, None),
            )
        ]
        for ip, next_ip in ((CPE, AP), (AP, SWITCH)):
            install = requests.index((ip, "POST", UPDATE, None))
            next_start = requests.index((next_ip, "POST", REBOOT, None))
            assert (ip, "GET", BOOTBANK, ((2, VERSION), (1, "1.0.0"))) in requests[
                install + 1:next_start
            ]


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
            assert (AP, "GET", BOOTBANK, ((2, VERSION), (1, "1.0.0"))) in requests
        assert writes(requests) == expected


@MULTI_DEVICE
@SCHEDULED_TIMING_BUG
def test_cutoff_allows_active_recovery_but_blocks_another_start(target, admin_password):
    requests = []

    def expire_cutoff():
        with sqlite3.connect(target.db_path) as database:
            assert database.execute(
                "UPDATE firmware_window_timing SET cutoff_utc = ? WHERE family = 'tns-100'",
                (datetime.now(timezone.utc).isoformat(),),
            ).rowcount == 1

    handlers = {
        AP: firmware_handler(AP, requests, model="TNS-100", on_upload=expire_cutoff),
        SWITCH: firmware_handler(SWITCH, requests, model="TNS-100"),
    }
    with fleet(target, admin_password, handlers) as client:
        add_device(client, AP, "switch")
        add_device(client, SWITCH, "switch")
        upload(client, RADIO_IMAGE)
        upload(client, SWITCH_IMAGE)
        save_schedule(client, selected_firmware_tns100=SWITCH_IMAGE)
        devices = completed_job(client, scheduled_job(client))
        check_scheduled_start(devices, requests)
        assert devices[AP]["status"] == "success"
        assert devices[SWITCH]["deferral_reason"] == "cutoff_reached"
        assert writes(requests) == [
            (AP, "POST", REBOOT, None), (AP, "PUT", UPDATE, SWITCH_IMAGE),
            (AP, "POST", UPDATE, None),
        ]
