"""Trace Firmware Hold through the file list and the scheduled queue preview."""

import sqlite3
import subprocess
import sys
from contextlib import ExitStack
from dataclasses import replace
from datetime import datetime, timedelta, timezone
from pathlib import Path
from secrets import token_urlsafe
from tempfile import TemporaryDirectory

import pytest

from .auth import complete_setup, login
from .target import configured_target


VERSION = "1.12.3.55002"
MODELS = {"ap": "TNA-301", "switch": "TNS-100"}
FAMILIES = {"ap": "tna-30x", "switch": "tns-100"}
FILES = {"tna-30x": "selected_firmware_30x", "tna-303l": "selected_firmware_303l",
         "tns-100": "selected_firmware_tns100"}
EPOCH = 1780369200
BOUNDARIES = {"at_cutoff": 0, "before_cutoff": -1, "after_cutoff": 1}


@pytest.fixture(scope="session")
def fixed_wall_clock(tmp_path_factory):
    directory = tmp_path_factory.mktemp("firmware-hold-clock")
    library = directory / "clock.so"
    source = f"""
#define _GNU_SOURCE
#include <dlfcn.h>
#include <time.h>

int clock_gettime(clockid_t clock, struct timespec *result) {{
    if (clock == CLOCK_REALTIME) {{
        *result = (struct timespec){{.tv_sec = {EPOCH}, .tv_nsec = 0}};
        return 0;
    }}
    int (*read_clock)(clockid_t, struct timespec *) = dlsym(RTLD_NEXT, "clock_gettime");
    return read_clock(clock, result);
}}
"""
    subprocess.run(["cc", "-shared", "-fPIC", "-x", "c", "-", "-o", str(library), "-ldl"],
                   input=source, text=True, check=True, timeout=15)
    return library


@pytest.fixture(scope="module")
def confirmation_targets(request):
    with ExitStack() as cleanup:
        targets = {}
        for mode in ("real", "fixed") if sys.platform == "linux" else ("real",):
            workspace = cleanup.enter_context(TemporaryDirectory(prefix="firmware-hold-", dir="/tmp"))
            target = configured_target(Path(workspace))
            if mode == "fixed":
                library = request.getfixturevalue("fixed_wall_clock")
                command = target.start_command or [
                    sys.executable, "-m", "uvicorn", "updater.app:app",
                    "--host", "{host}", "--port", "{port}",
                ]
                target = replace(target, start_command=["env", f"LD_PRELOAD={library}", *command])
                now = datetime.fromtimestamp(EPOCH, timezone.utc)
            else:
                now = datetime.now(timezone.utc)
            manager = cleanup.enter_context(target.start())
            client = cleanup.enter_context(manager.client())
            setup(client, token_urlsafe(24))
            scope = site(client, "In scope")
            outside = site(client, "Out of scope")
            images = configure(client, now, scope=scope)
            targets[mode] = manager, client, now, scope, outside, images
        yield targets


def setup(client, password):
    complete_setup(client, password)
    login(client, "admin", password)


def site(client, name):
    return client.post("/api/sites", data={"name": name}).raise_for_status().json()["id"]


def configure(client, now, *, scope=None, ages=None):
    settings = {
        "timezone": "UTC", "temperature_unit": "c",
        "schedule_days": "mon,tue,wed,thu,fri,sat,sun",
        "schedule_start_hour": str(now.hour), "schedule_end_hour": str((now.hour + 3) % 24),
        "weather_check_enabled": "false", "firmware_canary_hold_days": "6",
        "firmware_window_ramp_minutes": "[120]",
    }
    if scope is not None:
        settings.update(schedule_scope="sites", schedule_scope_data=str(scope))
    images = {}
    for family, age in (ages or {"tna-30x": 1, "tns-100": 1}).items():
        date = (now - timedelta(days=age)).strftime("%Y%m%d")
        name = f"{family}-1.12.3-r55002-{date}-x.bin"
        client.post("/api/upload-firmware", files={"file": (name, family.encode())}).raise_for_status()
        settings[FILES[family]] = images[family] = name
    client.put("/api/settings", json=settings, timeout=12).raise_for_status()
    client.put("/api/settings", json={"schedule_enabled": "true"}).raise_for_status()
    return images


def seed_device(database, ip, role, site_id, *, model=None, seen=None, version="1.0.0",
                error=None, enabled=True, confirmed=False):
    # The API has no way to import past poll results or confirmation history.
    database.execute(
        "INSERT INTO devices(ip, role, tower_site_id, username, password, model, firmware_version, "
        "last_seen, last_error, enabled) VALUES (?, ?, ?, 'fake', '', ?, ?, ?, ?, ?)",
        (ip, role, site_id, model or MODELS[role], version, seen, error, enabled),
    )
    if confirmed:
        database.execute(
            "INSERT INTO firmware_confirmations(ip, version, confirmed_at) "
            "VALUES (?, ?, CURRENT_TIMESTAMP)", (ip, VERSION),
        )


def hold(client, filename):
    files = client.get("/api/firmware-files").raise_for_status().json()["files"]
    return next(row["effective_hold"] for row in files if row["name"] == filename)


def pending(client):
    preview = client.get("/api/scheduler/preview").raise_for_status().json()
    return {row["ip"]: row["held"] for row in preview["devices"] if row["needs_update"]}


def test_fw06_held_family_leaves_other_family_eligible(manager, admin_client):
    now = datetime.now(timezone.utc)
    images = configure(admin_client, now, ages={"tna-30x": 30, "tna-303l": 1})
    with sqlite3.connect(manager.db_path) as database:
        seed_device(database, "192.0.2.1", "ap", None)
        seed_device(database, "192.0.2.2", "ap", None, model="TNA-303L")
    assert hold(admin_client, images["tna-30x"])["held"] is False
    assert hold(admin_client, images["tna-303l"])["held"] is True
    assert pending(admin_client) == {"192.0.2.1": False, "192.0.2.2": True}


def test_fw09_file_and_queue_agree_before_and_after_confirmation(manager, admin_client):
    now = datetime.now(timezone.utc)
    scope = site(admin_client, "In scope")
    image = configure(admin_client, now, scope=scope, ages={"tna-30x": 1})["tna-30x"]
    with sqlite3.connect(manager.db_path) as database:
        seed_device(database, "192.0.2.1", "ap", scope, seen=now.isoformat(), version=VERSION)
        seed_device(database, "192.0.2.2", "ap", scope)
    assert hold(admin_client, image)["held"] is True
    assert pending(admin_client) == {"192.0.2.2": True}
    with sqlite3.connect(manager.db_path) as database:
        database.execute(
            "INSERT INTO firmware_confirmations(ip, version, confirmed_at) "
            "VALUES (?, ?, ?)", ("192.0.2.1", VERSION, now.isoformat()),
        )
    assert hold(admin_client, image)["cleared_by_device"] is True
    assert pending(admin_client) == {"192.0.2.2": False}


@pytest.mark.parametrize("role", ["ap", "switch"])
@pytest.mark.parametrize("case", [
    "valid", "wrong_version", "unconfirmed", "stale", "missing_seen", "invalid_seen",
    "error", "disabled", "other_site", "wrong_family", *BOUNDARIES,
])
def test_fw10_to_fw35_confirmation_boundaries(confirmation_targets, role, case):
    mode = "fixed" if case in BOUNDARIES else "real"
    if mode not in confirmation_targets:
        pytest.skip("The exact freshness boundary uses a Linux process clock.")
    manager, client, now, scope, outside, images = confirmation_targets[mode]
    proof_site = outside if case == "other_site" else scope
    seen = {
        "stale": (now - timedelta(days=2)).isoformat(),
        "missing_seen": None,
        "invalid_seen": "invalid",
    }.get(case, now.isoformat())
    if case in BOUNDARIES:
        seen = (now - timedelta(days=1) + timedelta(microseconds=BOUNDARIES[case])).isoformat()
    with sqlite3.connect(manager.db_path) as database:
        database.execute("DELETE FROM firmware_confirmations")
        database.execute("DELETE FROM devices")
        seed_device(
            database, "192.0.2.1", role, proof_site, seen=seen,
            version="1.1.0" if case == "wrong_version" else VERSION,
            model=({"ap": "TNA-303L", "switch": "TNA-301"}[role]
                   if case == "wrong_family" else None),
            error="Synthetic poll failure." if case == "error" else None,
            enabled=case != "disabled", confirmed=case != "unconfirmed",
        )
        seed_device(database, "192.0.2.2", role, scope)
        if role == "switch":
            seed_device(database, "192.0.2.3", "ap", scope, seen=now.isoformat(),
                        version=VERSION, confirmed=True)
            seed_device(database, "192.0.2.4", "ap", scope)

    cleared = case in {"valid", "at_cutoff", "after_cutoff"}
    status = hold(client, images[FAMILIES[role]])
    assert status["held"] is not cleared
    assert status["confirmed_by"] == ("192.0.2.1" if cleared else None)
    queue = pending(client)
    assert queue["192.0.2.2"] is not cleared
    if cleared:
        assert "192.0.2.1" not in queue
    if role == "switch":
        assert queue["192.0.2.4"] is False


@pytest.mark.parametrize("failed_role", ["ap", "switch"])
def test_fw36_and_fw37_unreadable_confirmation_fleet_keeps_both_families_held(
    manager, admin_client, failed_role,
):
    now = datetime.now(timezone.utc)
    scope = site(admin_client, "In scope")
    outside = site(admin_client, "Out of scope")
    images = configure(admin_client, now, scope=scope)
    with sqlite3.connect(manager.db_path) as database:
        for index, role in enumerate(MODELS, start=1):
            seed_device(database, f"192.0.2.{index}", role, scope, seen=now.isoformat(),
                        version=VERSION, confirmed=True)
        seed_device(database, "192.0.2.3", failed_role, outside)
    assert all(hold(admin_client, image)["held"] is False for image in images.values())

    with sqlite3.connect(manager.db_path) as database:
        columns = [row[1] for row in database.execute("PRAGMA table_info(devices)")]
        projection = ", ".join(
            "CASE WHEN ip = '192.0.2.3' THEN json_extract('invalid', '$') ELSE model END AS model"
            if column == "model" else column for column in columns
        )
        database.execute("ALTER TABLE devices RENAME TO saved_devices")
        database.execute(f"CREATE VIEW devices AS SELECT {projection} FROM saved_devices")
    assert all(hold(admin_client, image)["held"] is True for image in images.values())
    preview = admin_client.get("/api/scheduler/preview").raise_for_status().json()
    assert not any(row["needs_update"] and not row["held"] for row in preview["devices"])
