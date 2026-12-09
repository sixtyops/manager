"""Trace Firmware Hold through scheduler decisions and fake device calls."""

import time
from contextlib import contextmanager
from datetime import datetime, timedelta, timezone

import pytest

from .auth import complete_setup, login
from .fakes.tachyon_firmware import BOOTBANK, REBOOT, UPDATE, firmware_handler
from .firmware_support import FirmwareClock, firmware_snapshot, offline_firmware_target
from .test_firmware_queue import (
    SCHEDULED_TIMING_BUG, check_bank_read, check_scheduled_start, completed_job, save_settings, writes,
)


VERSION = "1.12.3.55002"
PROOF, CANDIDATE, AP_PROOF, AP_CANDIDATE = ("192.0.2." + str(i) for i in range(1, 5))
MODELS = {"ap": "TNA-301", "switch": "TNS-100"}
FAMILIES = {"ap": "tna-30x", "switch": "tns-100"}
FILES = {"tna-30x": "selected_firmware_30x", "tna-303l": "selected_firmware_303l",
         "tns-100": "selected_firmware_tns100"}
SITES = {1: "In scope", 2: "Out of scope"}
BOUNDARIES = {"at_cutoff": 0, "before_cutoff": -1, "after_cutoff": 1}
CLEARED = {"valid", "at_cutoff", "after_cutoff"}
CASES = [
    "valid", "wrong_version", "unconfirmed", "stale", "missing_seen", "invalid_seen",
    "error", "disabled", "other_site", "wrong_family", *BOUNDARIES,
]
SYSTEM = "/cgi.lua/status?type=system"


@pytest.fixture
def clock(target):
    start = datetime.now(timezone.utc).replace(hour=10, minute=30, second=0, microsecond=0)
    return FirmwareClock(target, start, freeze_python=True)


def observation(role, now, case="valid"):
    seen = {
        "stale": (now - timedelta(days=2)).isoformat(),
        "missing_seen": None,
        "invalid_seen": "invalid",
    }.get(case, now.isoformat())
    if case in BOUNDARIES:
        seen = (now - timedelta(days=1) + timedelta(microseconds=BOUNDARIES[case])).isoformat()
    return {
        "role": role,
        "model": {"ap": "TNA-303L", "switch": "TNA-301"}[role]
        if case == "wrong_family" else MODELS[role],
        "site_id": 2 if case == "other_site" else 1,
        "version": "1.1.0" if case == "wrong_version" else VERSION,
        "seen": seen,
        "error": "Synthetic poll failure." if case == "error" else None,
        "enabled": case != "disabled",
        "confirmed_version": None if case == "unconfirmed" else VERSION,
    }


@contextmanager
def fleet(target, password, clock, requests, models, *, observations=None, fault=None):
    observations = observations or {}
    handlers = {
        ip: firmware_handler(ip, requests, model=record["model"], version=record["version"])
        for ip, record in observations.items()
    }
    handlers.update({ip: firmware_handler(ip, requests, model=model) for ip, model in models.items()})
    snapshot, seed = firmware_snapshot(target, sites=SITES, observations=observations)
    with (
        offline_firmware_target(
            target, (), clock=clock, device_handlers=handlers, snapshot=snapshot,
            confirmation_fault=fault,
        ) as launch,
        launch.start(seed_db=seed) as manager,
        manager.client() as client,
    ):
        complete_setup(client, password)
        login(client, "admin", password)
        save_settings(client, timezone="UTC", schedule_enabled="false")
        reported_time = client.get("/api/time").raise_for_status().json()["iso"]
        assert datetime.fromisoformat(reported_time) == clock.now()
        yield client


def add_device(client, ip, *, role="ap"):
    path = "/api/aps" if role == "ap" else "/api/switches"
    client.post(path, data={
        "ip": ip, "username": "fake", "password": "fake-password", "tower_site_id": 1,
    }).raise_for_status()


def configure(client, clock, ages, *, start_hour_offset=0):
    now = clock.now()
    start_hour = (now.hour + start_hour_offset) % 24
    settings = {
        "schedule_days": "mon,tue,wed,thu,fri,sat,sun",
        "schedule_start_hour": str(start_hour), "schedule_end_hour": str((start_hour + 3) % 24),
        "schedule_scope": "sites", "schedule_scope_data": "1",
        "weather_check_enabled": "false", "temperature_unit": "c",
        "firmware_canary_hold_days": "6", "firmware_window_ramp_minutes": "[120]",
    }
    images = {}
    for family, age in ages.items():
        date = (now - timedelta(days=age)).strftime("%Y%m%d")
        name = f"{family}-1.12.3-r55002-{date}-x.bin"
        client.post("/api/upload-firmware", files={"file": (name, family.encode())}).raise_for_status()
        settings[FILES[family]] = images[family] = name
    save_settings(client, **settings)
    return images


def hold(client, filename):
    files = client.get("/api/firmware-files").raise_for_status().json()["files"]
    return next(row["effective_hold"] for row in files if row["name"] == filename)


def pending(client):
    preview = client.get("/api/scheduler/preview").raise_for_status().json()
    return {row["ip"]: row["held"] for row in preview["devices"] if row["needs_update"]}


def job_ids(client):
    history = client.get("/api/job-history").raise_for_status().json()
    assert history["total"] == len(history["jobs"])
    return {job["job_id"] for job in history["jobs"]}


def new_job_id(client, before):
    deadline = time.monotonic() + 45
    while time.monotonic() < deadline:
        jobs = job_ids(client) - before
        if jobs:
            job_id, = jobs
            assert job_id
            return job_id
        time.sleep(0.1)
    pytest.fail("The firmware job did not reach history.")


def check_decision(client, requests, expected, *, held_families=()):
    before = job_ids(client)
    start = len(requests)
    save_settings(client, schedule_enabled="true")
    if not expected:
        status = client.get("/api/scheduler/status").raise_for_status().json()
        assert status["state"] == "blocked_firmware_hold", status
        assert status["current_job_id"] is None
        assert all(family in status["block_reason"] for family in held_families)
        assert job_ids(client) == before
        assert writes(requests[start:]) == []
        return

    job_id = new_job_id(client, before)
    devices = completed_job(client, job_id)
    calls = requests[start:]
    assert job_ids(client) == before | {job_id}
    check_scheduled_start(devices, calls, expected)
    assert {ip: row["status"] for ip, row in devices.items()} == dict.fromkeys(expected, "success")
    assert writes(calls) == [
        (ip, method, path, detail)
        for ip, image in expected.items()
        for method, path, detail in (
            ("POST", REBOOT, None), ("PUT", UPDATE, image), ("POST", UPDATE, None),
        )
    ]
    for ip in expected:
        check_bank_read(calls, ip)


def check_polled(requests, *ips):
    assert {(ip, "GET", SYSTEM, None) for ip in ips}.issubset(requests)


@SCHEDULED_TIMING_BUG
def test_fw06_held_family_leaves_other_family_eligible(target, admin_password, clock):
    requests = []
    models = {PROOF: "TNA-301", CANDIDATE: "TNA-303L"}
    with fleet(target, admin_password, clock, requests, models) as client:
        add_device(client, PROOF)
        add_device(client, CANDIDATE)
        check_polled(requests, PROOF, CANDIDATE)
        images = configure(client, clock, {"tna-30x": 30, "tna-303l": 1})
        assert hold(client, images["tna-30x"])["held"] is False
        assert hold(client, images["tna-303l"])["held"] is True
        check_decision(client, requests, {PROOF: images["tna-30x"]})


@SCHEDULED_TIMING_BUG
def test_fw09_file_and_queue_agree_before_and_after_confirmation(target, admin_password, clock):
    requests = []
    models = dict.fromkeys((PROOF, CANDIDATE), MODELS["switch"])
    with fleet(target, admin_password, clock, requests, models) as client:
        add_device(client, PROOF, role="switch")
        add_device(client, CANDIDATE, role="switch")
        check_polled(requests, PROOF, CANDIDATE)
        images = configure(client, clock, {"tna-30x": 30, "tns-100": 1})
        image = images["tns-100"]
        assert hold(client, image)["held"] is True
        check_decision(client, requests, {}, held_families=("tns-100",))
        save_settings(client, schedule_enabled="false")

        before = job_ids(client)
        started = client.post("/api/update-device", data={
            "ip": PROOF, "firmware_file": images["tna-30x"], "firmware_file_tns100": image,
        }).raise_for_status().json()
        assert new_job_id(client, before) == started["job_id"]
        devices = completed_job(client, started["job_id"])
        assert set(devices) == {PROOF}
        assert devices[PROOF]["status"] == "success", devices[PROOF]["progress_message"]
        assert writes(requests) == [
            (PROOF, "POST", REBOOT, None), (PROOF, "PUT", UPDATE, image),
            (PROOF, "POST", UPDATE, None),
        ]
        install = requests.index((PROOF, "POST", UPDATE, None))
        assert (PROOF, "GET", BOOTBANK, ((2, VERSION), (1, "1.0.0"))) in requests[install + 1:]
        client.post(f"/api/switches/{PROOF}/poll").raise_for_status()
        status = hold(client, image)
        assert (status["held"], status["cleared_by_device"], status["confirmed_by"]) == (
            False, True, PROOF,
        )
        check_decision(client, requests, {CANDIDATE: image})


@pytest.mark.parametrize(("role", "case"), [
    pytest.param(role, case, id=f"{role}-{case}",
                 marks=(SCHEDULED_TIMING_BUG,) if role == "switch" or case in CLEARED else ())
    for role in MODELS for case in CASES
])
def test_fw10_to_fw35_confirmation_boundaries(target, admin_password, clock, role, case):
    requests = []
    observations = {PROOF: observation(role, clock.now(), case)}
    models = {CANDIDATE: MODELS[role]}
    if role == "switch":
        observations[AP_PROOF] = observation("ap", clock.now())
        models[AP_CANDIDATE] = MODELS["ap"]
    with fleet(target, admin_password, clock, requests, models, observations=observations) as client:
        add_device(client, CANDIDATE, role=role)
        if role == "switch":
            add_device(client, AP_CANDIDATE)
        check_polled(requests, *models)

        images = configure(client, clock, dict.fromkeys(FAMILIES.values(), 1))
        cleared = case in CLEARED
        family = FAMILIES[role]
        status = hold(client, images[family])
        assert (status["held"], status["confirmed_by"]) == (
            not cleared, PROOF if cleared else None,
        )
        expected = {}
        if role == "switch":
            assert hold(client, images["tna-30x"])["confirmed_by"] == AP_PROOF
            expected[AP_CANDIDATE] = images["tna-30x"]
        if cleared:
            expected[CANDIDATE] = images[family]
        check_decision(client, requests, expected, held_families=(family,))


@pytest.mark.parametrize("failed_role", ["ap", "switch"])
def test_fw36_and_fw37_unreadable_confirmation_fleet_keeps_both_families_held(
    target, admin_password, clock, failed_role,
):
    requests = []
    fault = target.work_dir / "confirmation-fault.txt"
    observations = {AP_PROOF: observation("ap", clock.now()),
                    PROOF: observation("switch", clock.now())}
    models = {AP_CANDIDATE: MODELS["ap"], CANDIDATE: MODELS["switch"]}
    with fleet(target, admin_password, clock, requests, models,
               observations=observations, fault=fault) as client:
        add_device(client, AP_CANDIDATE)
        add_device(client, CANDIDATE, role="switch")
        check_polled(requests, *models)

        images = configure(client, clock, dict.fromkeys(FAMILIES.values(), 1), start_hour_offset=1)
        save_settings(client, schedule_enabled="true")
        status = client.get("/api/scheduler/status").raise_for_status().json()
        assert status["state"] == "idle"
        assert job_ids(client) == set()
        assert pending(client) == dict.fromkeys(models, False)
        assert all(hold(client, image)["held"] is False for image in images.values())

        save_settings(client, schedule_enabled="false")
        fault.write_text(failed_role)
        clock.advance(timedelta(hours=1))
        assert all(hold(client, image)["held"] is True for image in images.values())
        check_decision(client, requests, {}, held_families=tuple(FAMILIES.values()))
        assert pending(client) == dict.fromkeys(models, True)
