"""Trace legacy rollout isolation and a persistent scheduled queue stop."""

import json
from datetime import datetime, timedelta

import pytest

from .auth import complete_setup, login
from .fakes.tachyon_firmware import REBOOT, UPDATE, firmware_handler
from .firmware_support import FirmwareClock, firmware_snapshot, offline_firmware_target
from .test_firmware_hold import new_job_id
from .test_firmware_queue import (
    RADIO_IMAGE,
    SCHEDULED_TIMING_BUG,
    SWITCH_IMAGE,
    VERSION,
    ScheduledTimingUnavailable,
    check_scheduled_start,
    completed_job,
    configure_schedule,
    save_settings,
    upload,
    writes,
)
from .test_firmware_windows import (
    FIRST,
    NEXT_IMAGE,
    NEXT_VERSION,
    SECOND,
    THIRD,
    START,
    STOPS,
    SYSTEM,
    check_no_admission,
    configure,
    flash,
    history_ids,
    read,
    register,
    resolve,
    switch,
)


def assert_target_time(client, clock):
    assert datetime.fromisoformat(read(client, "/api/time")["iso"]) == clock.now()


def legacy_status(client):
    return read(client, "/api/scheduler/status").get("rollout")


class LegacyRolloutIdentityUnavailable(AssertionError):
    pass


@pytest.mark.parametrize("membership", [
    pytest.param(True, id="FW-01-membership", marks=SCHEDULED_TIMING_BUG),
    pytest.param(False, id="FW-04-paused", marks=pytest.mark.known_bug(
        reason="Python scheduler status omits the legacy rollout ID and firmware file.",
        issue="https://github.com/sixtyops/manager/issues/1098",
        raises=LegacyRolloutIdentityUnavailable,
    )),
])
@pytest.mark.timeout(120)
def test_scheduler_uses_live_inventory_independently_of_legacy_rollout(
    target, admin_password, membership,
):
    clock = FirmwareClock(target, START, freeze_python=True)
    legacy = {
        "id": 7,
        "firmware_file": RADIO_IMAGE if membership else "tna-30x-1.12.2-r55001-20200101-x.bin",
        "target_version": VERSION if membership else "1.12.2.55001",
        "status": "active" if membership else "paused",
        "pause_reason": None if membership else "Paused legacy rollout",
        "members": [
            {"ip": FIRST, "phase_assigned": "pct10", "status": "updated"},
            {"ip": SECOND, "phase_assigned": "pct25", "status": "pending"},
        ] if membership else [],
    }
    snapshot, seed = firmware_snapshot(target, sites={}, observations={}, legacy_rollout=legacy)
    requests = []
    handlers = {FIRST: firmware_handler(FIRST, requests)}
    if membership:
        handlers[THIRD] = firmware_handler(THIRD, requests)
    with (
        offline_firmware_target(
            target, (), clock=clock, device_handlers=handlers,
            snapshot=snapshot,
        ) as launch,
        launch.start(seed_db=seed) as manager,
        manager.client() as client,
    ):
        complete_setup(client, admin_password)
        login(client, "admin", admin_password)
        register(client, FIRST, "aps")
        if membership:
            register(client, THIRD, "aps")
        if not membership:
            upload(client, legacy["firmware_file"], b"retired radio image")
        upload(client, RADIO_IMAGE)
        configure_schedule(client, clock.now())
        assert_target_time(client, clock)
        before = legacy_status(client)
        if membership:
            assert before is None
        else:
            assert before is not None
            assert (before["status"], before["pause_reason"]) == ("paused", legacy["pause_reason"])
        preview = read(client, "/api/scheduler/preview")
        assert [
            (row["ip"], row["current_firmware"], row["target_firmware"], row["needs_update"])
            for row in preview["devices"]
        ] == ([(FIRST, "1.0.0", VERSION, True), (THIRD, "1.0.0", VERSION, True)]
             if membership else [(FIRST, "1.0.0", VERSION, True)])
        assert (FIRST, "GET", SYSTEM, None) in requests
        assert writes(requests) == []
        assert history_ids(client) == set()
        save_settings(client, schedule_enabled="true")
        job_id = new_job_id(client, set())
        devices = completed_job(client, job_id, timeout=75)
        expected_ips = {FIRST, THIRD} if membership else {FIRST}
        assert history_ids(client) == {job_id}
        assert read(client, f"/api/job/{job_id}")["firmware_names"]["tna-30x"] == RADIO_IMAGE
        after = legacy_status(client)
        assert read(client, STOPS) == []
        missing_identity = False
        if membership:
            assert after is None
        else:
            assert after is not None
            assert (after["status"], after["pause_reason"]) == ("paused", legacy["pause_reason"])
            identity = {key: legacy[key] for key in ("id", "firmware_file")}
            before_identity = {key: before[key] for key in identity if key in before}
            after_identity = {key: after[key] for key in identity if key in after}
            missing_identity = not before_identity and not after_identity
            if not missing_identity:
                assert before_identity == after_identity == identity
        try:
            check_scheduled_start(devices, requests, expected_ips)
        except ScheduledTimingUnavailable:
            if not missing_identity:
                raise
        else:
            assert {ip: (row["status"], row["new_version"]) for ip, row in devices.items()} == {
                ip: ("success", VERSION) for ip in expected_ips
            }
            assert writes(requests) == [
                (ip, method, path, detail) for ip in sorted(expected_ips)
                for method, path, detail in (
                    ("POST", REBOOT, None),
                    ("PUT", UPDATE, RADIO_IMAGE),
                    ("POST", UPDATE, None),
                )
            ]
        if missing_identity:
            raise LegacyRolloutIdentityUnavailable("Scheduler status omits the legacy rollout identity.")


@SCHEDULED_TIMING_BUG
@pytest.mark.timeout(150)
def test_fw05_first_failed_upload_stops_the_admitted_queue_across_restart(target, admin_password):
    clock = FirmwareClock(target, START, freeze_python=True)
    requests = []
    handlers = {
        FIRST: switch(FIRST, requests, reject_upload=lambda: True),
        SECOND: switch(SECOND, requests),
    }
    with offline_firmware_target(target, (), clock=clock, device_handlers=handlers) as launch:
        with launch.start() as manager, manager.client() as client:
            complete_setup(client, admin_password)
            login(client, "admin", admin_password)
            for ip in (SECOND, FIRST):
                register(client, ip)
            configure(client, clock.now(), firmware_window_ramp_minutes="[120]")
            assert_target_time(client, clock)
            assert {ip for ip, method, path, _ in requests if (method, path) == ("GET", SYSTEM)} == {
                FIRST, SECOND,
            }
            assert read(client, STOPS) == []
            assert history_ids(client) == set()
            save_settings(client, schedule_enabled="true")
            job_id = new_job_id(client, set())
            devices = completed_job(client, job_id, timeout=75)
            assert read(client, f"/api/job/{job_id}")["firmware_names"]["tns-100"] == SWITCH_IMAGE
            check_scheduled_start(devices, requests, handlers)
            assert (devices[FIRST]["status"], devices[SECOND]["status"]) == ("failed", "cancelled")
            prior_writes = flash(FIRST, SWITCH_IMAGE)[:2]
            assert writes(requests) == prior_writes
            stop, = read(client, STOPS)
            assert stop["id"]
            assert (stop["job_id"], stop["device_ip"], stop["resolved_at"]) == (job_id, FIRST, None)
            assert json.loads(stop["window_key"]) == ["firmware", START.date().isoformat()]
            assert stop["reason"] == devices[FIRST]["error"]
            assert "firmware upload failed" in stop["reason"].lower()
            response = resolve(client, stop)
            assert response.status_code == 409
            assert response.json()["detail"] == "This maintenance window is stopped and cannot be resumed"
            assert read(client, STOPS) == [stop]

        clock.advance(timedelta(days=1))
        with launch.start() as manager, manager.client() as client:
            login(client, "admin", admin_password)
            assert_target_time(client, clock)
            assert read(client, STOPS) == [stop]
            upload(client, NEXT_IMAGE, b"distinct switch artifact")
            reason = f"Firmware queue stopped at {FIRST}; resolve the failure before a later window"
            for image, version in ((SWITCH_IMAGE, VERSION), (NEXT_IMAGE, NEXT_VERSION)):
                save_settings(client, schedule_enabled="true", selected_firmware_tns100=image)
                check_no_admission(client, {job_id}, requests, prior_writes, "blocked_safety", reason)
                preview = read(client, "/api/scheduler/preview")
                assert datetime.fromisoformat(preview["window_start"]).date() == clock.now().date()
                assert [
                    (row["ip"], row["target_firmware"], row["needs_update"],
                     row["held"], row["hold_reason"])
                    for row in preview["devices"]
                ] == [(ip, version, True, True, reason) for ip in (FIRST, SECOND)]
                assert read(client, STOPS) == [stop]
