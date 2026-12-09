"""Trace maintenance windows through the public scheduler and Tachyon APIs."""

import json
import time
from datetime import datetime, timedelta, timezone
from threading import Event
from zoneinfo import ZoneInfo, available_timezones

import pytest

from .auth import complete_setup, login
from .fakes import serve_fake_devices
from .fakes.tachyon_firmware import BOOTBANK, REBOOT, UPDATE, firmware_handler
from .firmware_support import FirmwareClock, loopback_address, offline_firmware_target
from .test_firmware_queue import (
    MULTI_DEVICE,
    RADIO_IMAGE,
    SCHEDULED_TIMING_BUG,
    SWITCH_IMAGE,
    VERSION,
    check_bank_read,
    check_scheduled_start,
    configure_schedule,
    fleet,
    save_settings,
    upload,
    writes,
)


FIRST = "192.0.2.1"
SECOND = "192.0.2.2"
THIRD = "192.0.2.3"
NEXT_IMAGE = "tns-100-1.12.4-r55003-20200101-x.bin"
NEXT_VERSION = "1.12.4.55003"
START = datetime(2026, 1, 12, 10, 5, tzinfo=timezone.utc)
SYSTEM = "/cgi.lua/status?type=system"
STOPS = "/api/firmware-window-stops"
CUTOFF_HOLD = "Firmware admission cutoff has passed"


def read(client, path, **kwargs):
    return client.get(path, **kwargs).raise_for_status().json()


def switch(ip, requests, **kwargs):
    return firmware_handler(ip, requests, model="TNS-100", **kwargs)


def register(client, ip, resource="switches", site_id=None):
    data = {"ip": ip, "username": "admin", "password": "fake-password"}
    if site_id is not None:
        data["tower_site_id"] = site_id
    client.post(f"/api/{resource}", data=data, timeout=10).raise_for_status()


def configure(client, now, **settings):
    upload(client, RADIO_IMAGE)
    upload(client, SWITCH_IMAGE)
    configure_schedule(client, now, **{
        "selected_firmware_tns100": SWITCH_IMAGE,
        "firmware_window_ramp_minutes": "[30,90]",
        "firmware_update_cooldown_days": "0",
        **settings,
    })


def history_ids(client):
    return {job["job_id"] for job in read(client, "/api/job-history")["jobs"]}


def completed_after(client, previous, image, ips):
    deadline = time.monotonic() + 90
    while time.monotonic() < deadline:
        if new := history_ids(client) - previous:
            job_id, = new
            assert job_id
            job = read(client, f"/api/job/{job_id}")
            assert job["job_id"] == job_id
            assert job["status"] == "completed"
            assert job["firmware_names"]["tns-100"] == image
            assert set(job["devices"]) == set(ips)
            return job_id, job["devices"]
        time.sleep(0.1)
    pytest.fail("No new firmware job reached history within 90 seconds.")


def check_no_admission(client, previous, requests, prior_writes, state, reason):
    status = read(client, "/api/scheduler/status")
    assert (status["state"], status["block_reason"], status["current_job_id"]) == (
        state, reason, None,
    )
    assert history_ids(client) == previous
    assert writes(requests) == prior_writes


def flash(ip, image):
    return [(ip, "POST", REBOOT, None), (ip, "PUT", UPDATE, image), (ip, "POST", UPDATE, None)]


def failed_job(client, requests, local_start, ip=FIRST):
    save_settings(client, schedule_enabled="true")
    job_id, devices = completed_after(client, set(), SWITCH_IMAGE, [ip])
    check_scheduled_start(devices, requests, [ip])
    assert devices[ip]["status"] == "failed"
    assert writes(requests) == flash(ip, SWITCH_IMAGE)[:2]
    stop, = read(client, STOPS)
    assert stop["job_id"] == job_id
    assert stop["device_ip"] == ip
    assert stop["resolved_at"] is None
    assert json.loads(stop["window_key"]) == ["firmware", local_start.date().isoformat()]
    return stop


def resolve(client, stop):
    return client.post(f"{STOPS}/{stop['id']}/resolve", data={"resolution": "Inspected the device."})


def assert_cutoff(timing, start, ordinal, minutes):
    assert timing["ramp_ordinal"] == ordinal
    assert timing["ramp_limit_minutes"] == minutes
    expected = start.replace(minute=0, second=0, microsecond=0) + timedelta(
        minutes=minutes if minutes is not None else 165,
    )
    assert datetime.fromisoformat(timing["cutoff_utc"]) == expected


def switch_timing(client):
    return read(client, "/api/scheduler/preview")["family_timing"]["tns-100"]


@pytest.mark.parametrize("overnight", [True, False], ids=["FW-02-overnight", "FW-07-local-date"])
@SCHEDULED_TIMING_BUG
def test_window_stop_uses_schedule_local_start_date(target, admin_password, overnight):
    requests = []
    clock = FirmwareClock(target, START.replace(hour=23) if overnight else START)
    utc = clock.now()
    if overnight and clock.path is not None:
        zone = ZoneInfo("UTC")
    elif overnight:
        zone = next(
            ZoneInfo(name) for name in sorted(available_timezones())
            if "+" not in name and utc.astimezone(ZoneInfo(name)).hour == 23
        )
    else:
        zone = next(
            ZoneInfo(name) for name in ("Pacific/Kiritimati", "Pacific/Pago_Pago")
            if utc.astimezone(ZoneInfo(name)).date() != utc.date()
        )
    local = utc.astimezone(zone)
    with fleet(target, admin_password, {FIRST: switch(FIRST, requests, reject_upload=lambda: True)},
               clock=clock) as client:
        register(client, FIRST)
        configure(client, local, timezone=zone.key, firmware_window_ramp_minutes="[120]",
                  schedule_days=local.strftime("%a").lower())
        stop = failed_job(client, requests, local)
        if not overnight:
            return

        for minutes in (0, 60):
            if minutes:
                clock.advance(timedelta(minutes=minutes))
                assert clock.now().astimezone(zone).date() == local.date() + timedelta(days=1)
            save_settings(client, schedule_enabled="true")
            check_no_admission(client, {stop["job_id"]}, requests, flash(FIRST, SWITCH_IMAGE)[:2],
                       "blocked_safety", "This maintenance window stopped after a device failure")
            assert read(client, STOPS) == [stop]
            preview = read(client, "/api/scheduler/preview")
            assert datetime.fromisoformat(preview["window_start"]) == local.replace(
                minute=0, second=0, microsecond=0,
            )
            response = resolve(client, stop)
            assert response.status_code == 409
            assert response.json()["detail"] == "This maintenance window is stopped and cannot be resumed"


@MULTI_DEVICE
@SCHEDULED_TIMING_BUG
@pytest.mark.parametrize("already_current", [False, True], ids=["retry", "readback"])
@pytest.mark.timeout(225)
def test_fw05_failure_blocks_later_window_and_target_change_until_recovery(
    target, admin_password, already_current,
):
    failed, waiting = SECOND, FIRST
    requests = []
    clock = FirmwareClock(target, START)
    rejecting, repaired = Event(), Event()
    rejecting.set()
    failed_device = switch(failed, requests, reject_upload=rejecting.is_set)
    repaired_device = switch(failed, requests, version=NEXT_VERSION)

    def handle_failed_device(*args):
        handler = repaired_device if repaired.is_set() else failed_device
        handler(*args)

    handlers = {failed: handle_failed_device, waiting: switch(waiting, requests)}
    with fleet(target, admin_password, handlers, clock=clock) as client:
        register(client, failed)
        configure(client, clock.now(), firmware_window_ramp_minutes="[120]")
        stop = failed_job(client, requests, clock.now(), failed)
        previous = {stop["job_id"]}
        prior_writes = flash(failed, SWITCH_IMAGE)[:2]
        clock.advance(timedelta(days=1))
        register(client, waiting)
        upload(client, NEXT_IMAGE)
        for image, version in ((SWITCH_IMAGE, VERSION), (NEXT_IMAGE, NEXT_VERSION)):
            save_settings(client, selected_firmware_tns100=image, schedule_enabled="true")
            check_no_admission(client, previous, requests, prior_writes, "blocked_safety",
                       f"Firmware queue stopped at {failed}; resolve the failure before a later window")
            assert read(client, STOPS) == [stop]
            rows = read(client, "/api/scheduler/preview")["devices"]
            assert sorted((row["ip"], row["target_firmware"]) for row in rows) == [
                (waiting, version), (failed, version),
            ]

        rejecting.clear()
        if already_current:
            repaired.set()
            client.post(f"/api/switches/{failed}/poll").raise_for_status()
            inventory = read(client, "/api/switches")["switches"]
            assert {row["ip"]: row["firmware_version"] for row in inventory} == {
                failed: NEXT_VERSION, waiting: "1.0.0",
            }
        since = len(requests)
        resolve(client, stop).raise_for_status()
        assert read(client, STOPS) == []
        save_settings(client, schedule_enabled="true")
        recovery_id, devices = completed_after(client, previous, NEXT_IMAGE, [failed])
        assert devices[failed]["status"] == "success"
        assert devices[failed]["new_version"] == NEXT_VERSION
        if already_current:
            assert devices[failed]["old_version"] == NEXT_VERSION
            checks = {row["check"]: row["passed"] for row in devices[failed]["smoke_checks"]}
            assert checks["device_responsive"] is True
            assert checks["config_intact"] is True

        save_settings(client, schedule_enabled="true")
        _, devices = completed_after(client, previous | {recovery_id}, NEXT_IMAGE, [waiting])
        assert devices[waiting]["status"] == "success"
        assert devices[waiting]["new_version"] == NEXT_VERSION
        later = requests[since:]
        second_start = later.index((waiting, "POST", REBOOT, None))
        assert (failed, "GET", SYSTEM, None) in later[:second_start]
        recovery_writes = [] if already_current else flash(failed, NEXT_IMAGE)
        assert writes(later) == recovery_writes + flash(waiting, NEXT_IMAGE)


@MULTI_DEVICE
def test_fw08_inventory_matches_each_managed_site(target, admin_password):
    requests = []
    sites = [
        {f"192.0.2.{base + index}": model for index, model in enumerate(models)}
        for base, models in (
            (10, ["TNA-301", "TNA-303L", "TNA-301", "TNA-303L", "TNA-301", "TNS-100"]),
            (20, ["TNA-303L", "TNA-301", "TNA-303L", "TNA-301", "TNA-303L", "TNS-100"]),
        )
    ]
    handlers = {ip: firmware_handler(ip, requests, model=model)
                for site in sites for ip, model in site.items()}
    with fleet(target, admin_password, handlers) as client:
        site_ids = [
            client.post("/api/sites", data={"name": f"Site {index}"}).raise_for_status().json()["id"]
            for index in range(1, len(sites) + 1)
        ]
        for site_id, expected in zip(site_ids, sites):
            for ip, model in expected.items():
                register(client, ip, "switches" if model == "TNS-100" else "aps", site_id)
        for site_id, expected in zip(site_ids, sites):
            for resource in ("aps", "switches"):
                rows = read(client, f"/api/{resource}", params={"site_id": site_id})[resource]
                expected_rows = {
                    ip: (model, "tachyon", 1, "1.0.0", site_id)
                    for ip, model in expected.items()
                    if (model == "TNS-100") == (resource == "switches")
                }
                assert len(rows) == len(expected_rows)
                assert {
                    row["ip"]: (row["model"], row["vendor"], row["enabled"], row["firmware_version"],
                                row["tower_site_id"])
                    for row in rows
                } == expected_rows
    assert {ip for ip, method, path, _ in requests if (method, path) == ("GET", SYSTEM)} == set(handlers)
    assert writes(requests) == []


@MULTI_DEVICE
@SCHEDULED_TIMING_BUG
@pytest.mark.timeout(225)
def test_ramp_counts_used_windows_and_restarts_for_a_new_artifact(target, admin_password):
    requests = []
    clock = FirmwareClock(target, START)
    handlers = {ip: switch(ip, requests) for ip in (FIRST, SECOND, THIRD)}
    with fleet(target, admin_password, handlers, clock=clock) as client:
        ramp = "[30,90]" if clock.path is not None else "[120,120]"
        configure(client, clock.now(), firmware_window_ramp_minutes=ramp)
        previous, expected_writes = set(), []
        for ordinal, (ip, minutes, offset) in enumerate(
            [(FIRST, 30, 0), (SECOND, 90, 40), (THIRD, None, 60)], start=1,
        ):
            if clock.path is not None:
                clock.advance(timedelta(days=1, minutes=offset))
            register(client, ip)
            if clock.path is not None:
                assert_cutoff(switch_timing(client), clock.now().replace(hour=10), ordinal, minutes)
            save_settings(client, schedule_enabled="true")
            job_id, devices = completed_after(client, previous, SWITCH_IMAGE, [ip])
            if ordinal == 1:
                check_scheduled_start(devices, requests, [ip])
            assert devices[ip]["status"] == "success"
            assert devices[ip]["new_version"] == VERSION
            previous.add(job_id)
            expected_writes.extend(flash(ip, SWITCH_IMAGE))
            assert writes(requests) == expected_writes
            client.post(f"/api/switches/{ip}/poll").raise_for_status()
            if ordinal == 1:
                clock.advance(timedelta(days=1))
                save_settings(client, schedule_enabled="true")
                check_no_admission(client, previous, requests, expected_writes,
                                   "blocked_all_current", "All devices up to date")

        clock.advance(timedelta(days=1, minutes=-60))
        upload(client, NEXT_IMAGE, content=b"next offline switch image")
        save_settings(client, selected_firmware_tns100=NEXT_IMAGE)
        assert_cutoff(switch_timing(client), clock.now(), 1, 30)
        check_no_admission(client, previous, requests, expected_writes, "waiting", CUTOFF_HOLD)

        clock.advance(timedelta(days=1, minutes=-40))
        save_settings(client, schedule_enabled="true")
        if clock.path is not None:
            assert_cutoff(switch_timing(client), clock.now().replace(hour=10), 1, 30)
        _, devices = completed_after(client, previous, NEXT_IMAGE, handlers)
        assert {ip: (row["status"], row["new_version"]) for ip, row in devices.items()} == {
            ip: ("success", NEXT_VERSION) for ip in handlers
        }
        assert writes(requests) == expected_writes + [event for ip in handlers for event in flash(ip, NEXT_IMAGE)]


@MULTI_DEVICE
@SCHEDULED_TIMING_BUG
@pytest.mark.timeout(150)
def test_cutoff_survives_restart_and_ramp_edit_after_active_recovery(target, admin_password):
    requests, admitted_timing = [], []
    clock = FirmwareClock(target, START)

    def cross_cutoff():
        with running.client(cookies=client.cookies) as observer:
            admitted_timing.append(switch_timing(observer))
        if clock.path is not None:
            clock.advance(timedelta(minutes=25))

    handlers = {FIRST: switch(FIRST, requests, on_upload=cross_cutoff), SECOND: switch(SECOND, requests)}
    with (
        serve_fake_devices({loopback_address(ip): handler for ip, handler in handlers.items()}),
        offline_firmware_target(target, handlers, clock=clock) as launch,
    ):
        with launch.start() as running, running.client() as client:
            complete_setup(client, admin_password)
            login(client, "admin", admin_password)
            for ip in handlers:
                register(client, ip)
            ramp = "[30]" if clock.path is not None else "[120]"
            configure(client, clock.now(), firmware_window_ramp_minutes=ramp)
            save_settings(client, schedule_enabled="true")
            job_id, devices = completed_after(client, set(), SWITCH_IMAGE, handlers)
            check_scheduled_start(devices, requests, handlers)
            timing, = admitted_timing
            assert_cutoff(timing, START, 1, 30)
            assert devices[FIRST]["status"] == "success"
            assert devices[FIRST]["new_version"] == VERSION
            assert (devices[SECOND]["status"], devices[SECOND]["deferral_reason"]) == ("pending", "cutoff_reached")
            assert writes(requests) == flash(FIRST, SWITCH_IMAGE)
            check_bank_read(requests, FIRST)

        with launch.start() as running, running.client() as client:
            login(client, "admin", admin_password)
            assert switch_timing(client)["cutoff_utc"] == timing["cutoff_utc"]
            save_settings(client, firmware_window_ramp_minutes="[120]")
            settings = read(client, "/api/settings")["settings"]
            assert json.loads(settings["firmware_window_ramp_minutes"]) == [120]
            persisted = switch_timing(client)
            assert persisted["cutoff_utc"] == timing["cutoff_utc"]
            assert persisted["ramp_ordinal"] == 1
            status = read(client, "/api/scheduler/status")
            assert status["state"] == "waiting"
            assert status["current_job_id"] is None
            assert history_ids(client) == {job_id}
            assert writes(requests) == flash(FIRST, SWITCH_IMAGE)
