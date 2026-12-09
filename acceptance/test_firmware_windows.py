"""Trace firmware window identity, persisted cutoffs, and failure resolution."""

import hashlib
import json
import sqlite3
from datetime import datetime, timedelta, timezone
from zoneinfo import ZoneInfo

import pytest

from .auth import complete_setup, login


IMAGE = "tna-30x-1.12.3-r55002-20200101-x.bin"
NEXT_IMAGE = "tna-30x-1.12.4-r55003-20200101-x.bin"
CONTENT = b"offline window test image"
DAYS = "mon,tue,wed,thu,fri,sat,sun"
EARLY_ZONE = "Pacific/Pago_Pago"
LATE_ZONE = "Pacific/Kiritimati"


def preview(client):
    return client.get("/api/scheduler/preview").raise_for_status().json()


def add_image(client, filename=IMAGE):
    client.put("/api/settings", json={"timezone": "UTC", "weather_check_enabled": "false"}).raise_for_status()
    client.post("/api/upload-firmware", files={"file": (filename, CONTENT + filename.encode())}).raise_for_status()
    client.put("/api/settings", json={"selected_firmware_30x": filename}, timeout=25).raise_for_status()


def open_window(client, now, **overrides):
    client.put("/api/settings", json={
        "schedule_enabled": "true", "schedule_days": DAYS, "timezone": now.tzinfo.key,
        "schedule_start_hour": str(now.hour), "schedule_end_hour": str((now.hour + 3) % 24),
        "weather_check_enabled": "false", "temperature_unit": "c", "firmware_window_ramp_minutes": "[30,90]",
        **overrides,
    }).raise_for_status()


def key(day):
    return json.dumps(["firmware", day.isoformat()], separators=(",", ":"))


def seed_ap(database, ip, site_id=None, model="TNA-301"):
    database.execute(
        "INSERT INTO devices(ip, role, username, password, tower_site_id, model, firmware_version) "
        "VALUES (?, 'ap', 'fake', '', ?, ?, '1.0.0')",
        (ip, site_id, model),
    )


def seed_stop(database, ip, stopped_window, now):
    database.execute(
        "INSERT INTO firmware_window_stops(window_key, job_id, device_ip, gate, reason, stopped_at) "
        "VALUES (?, 'prior-test-job', ?, 'flash', 'Synthetic flash failure.', ?)",
        (stopped_window, ip, now.isoformat()),
    )


def test_fw01_and_fw04_legacy_records_stay_inert_across_restarts(target, admin_password):
    with target.start() as running, running.client() as client:
        complete_setup(client, admin_password)
        login(client, "admin", admin_password)
        add_image(client)
        now = datetime.now(ZoneInfo("UTC"))
        open_window(client, now)
        with sqlite3.connect(running.db_path) as database:
            legacy = database.execute(
                "INSERT INTO rollouts(firmware_file, status, pause_reason) "
                "VALUES ('legacy.bin', 'paused', 'Paused legacy rollout')",
            ).lastrowid
            database.execute(
                "INSERT INTO rollout_devices(rollout_id, ip, phase_assigned, status) "
                "VALUES (?, '192.0.2.10', 'pct10', 'updated')", (legacy,),
            )
            database.execute("INSERT INTO rollouts(firmware_file, status) VALUES ('new.bin', 'active')")
            seed_ap(database, "192.0.2.10")
        assert preview(client)["devices"][0]["target_firmware"] == "1.12.3.55002"
        with sqlite3.connect(running.db_path) as database:
            seed_stop(database, "192.0.2.10", key(now.date()), now)

    for _ in range(2):
        with target.start() as running, running.client() as client:
            login(client, "admin", admin_password)
            assert preview(client)["devices"][0]["needs_update"] is True
            stop, = client.get("/api/firmware-window-stops").raise_for_status().json()
            assert stop["device_ip"] == "192.0.2.10"
            assert stop["resolved_at"] is None
            # The API omits legacy rollout membership.
            with sqlite3.connect(running.db_path) as database:
                assert database.execute(
                    "SELECT status, pause_reason FROM rollouts WHERE id = ?", (legacy,),
                ).fetchone() == ("paused", "Paused legacy rollout")
                assert database.execute(
                    "SELECT rollout_id, ip, status FROM rollout_devices",
                ).fetchall() == [(legacy, "192.0.2.10", "updated")]


def test_fw02_overnight_window_keeps_its_start_date(manager, admin_client):
    utc = datetime.now(timezone.utc)
    offset = (1 - utc.hour + 12) % 24 - 12
    zone = ZoneInfo(f"Etc/GMT{(-offset):+d}")
    now = utc.astimezone(zone)
    start = (now - timedelta(days=1)).replace(hour=23, minute=0, second=0, microsecond=0)
    open_window(admin_client, now, schedule_days=start.strftime("%a").lower(),
                schedule_start_hour="23", schedule_end_hour="4")
    with sqlite3.connect(manager.db_path) as database:
        seed_stop(database, "192.0.2.10", key(start.date()), now)
    current = preview(admin_client)
    assert datetime.fromisoformat(current["window_start"]) == start
    assert datetime.fromisoformat(current["window_end"]).date() == now.date()
    stop_id = admin_client.get("/api/firmware-window-stops").raise_for_status().json()[0]["id"]
    assert admin_client.post(
        f"/api/firmware-window-stops/{stop_id}/resolve", data={"resolution": "Inspect device."},
    ).status_code == 409


def test_fw05_stop_persists_after_target_change_then_resume_checks_failed_device_first(
    manager, admin_client,
):
    add_image(admin_client)
    first = datetime.now(ZoneInfo(EARLY_ZONE))
    open_window(admin_client, first)
    failed = "192.0.2.20"
    waiting = "192.0.2.10"
    with sqlite3.connect(manager.db_path) as database:
        seed_ap(database, failed)
        seed_ap(database, waiting)
        seed_stop(database, failed, key(first.date()), first)
    stop_id = admin_client.get("/api/firmware-window-stops").raise_for_status().json()[0]["id"]
    assert all(device["held"] for device in preview(admin_client)["devices"])

    admin_client.put("/api/settings", json={"schedule_enabled": "false"}).raise_for_status()
    add_image(admin_client, NEXT_IMAGE)
    later = datetime.now(ZoneInfo(LATE_ZONE))
    assert later.date() > first.date()
    open_window(admin_client, later, firmware_window_ramp_minutes="[120]")
    blocked = preview(admin_client)
    assert failed in blocked["hold_reason"]
    assert [row["ip"] for row in blocked["devices"] if row["held"]] == [waiting, failed]
    assert admin_client.get("/api/firmware-window-stops").raise_for_status().json()[0]["id"] == stop_id

    admin_client.post(
        f"/api/firmware-window-stops/{stop_id}/resolve", data={"resolution": "Inspect device."},
    ).raise_for_status()
    assert admin_client.get("/api/firmware-window-stops").raise_for_status().json() == []
    resumed = preview(admin_client)["devices"]
    assert [(row["ip"], row["held"]) for row in resumed] == [(failed, False), (waiting, True)]

    with sqlite3.connect(manager.db_path) as database:
        database.execute(
            "UPDATE devices SET firmware_version = '1.12.4.55003' WHERE ip = ?", (failed,),
        )
        database.execute(
            "UPDATE firmware_window_stops SET expected_serial = 'fake-ap-20' WHERE id = ?", (stop_id,),
        )
    resumed = preview(admin_client)["devices"]
    assert [(row["ip"], row["needs_update"], row["held"]) for row in resumed] == [
        (failed, False, False), (waiting, True, True),
    ]


def test_fw07_window_identity_uses_schedule_local_date(manager, admin_client):
    utc = datetime.now(timezone.utc)
    now = next(utc.astimezone(ZoneInfo(zone)) for zone in (EARLY_ZONE, LATE_ZONE)
               if utc.astimezone(ZoneInfo(zone)).date() != utc.date())
    open_window(admin_client, now)
    with sqlite3.connect(manager.db_path) as database:
        seed_stop(database, "192.0.2.10", key(now.date()), now)
    current = preview(admin_client)
    assert datetime.fromisoformat(current["window_start"]).date() == now.date()
    assert current["hold_reason"] == "This maintenance window stopped after a device failure"


def test_fw08_inventory_matches_managed_sites(manager, admin_client):
    sites = [
        admin_client.post("/api/sites", data={"name": f"Site {index}"}).raise_for_status().json()["id"]
        for index in (1, 2)
    ]
    with sqlite3.connect(manager.db_path) as database:
        for site_index, site_id in enumerate(sites):
            for index in range(5):
                seed_ap(database, f"192.0.2.{10 * (site_index + 1) + index}", site_id,
                        model="TNA-301" if index % 2 == 0 else "TNA-303L")
            database.execute(
                "INSERT INTO devices(ip, role, username, password, tower_site_id, model, firmware_version) "
                "VALUES (?, 'switch', 'fake', '', ?, 'TNS-100', '1.0.0')",
                (f"192.0.2.{10 * (site_index + 1) + 5}", site_id),
            )
    for resource, count, models in (("aps", 5, {"TNA-301", "TNA-303L"}), ("switches", 1, {"TNS-100"})):
        for site_id in sites:
            rows = admin_client.get(f"/api/{resource}", params={"site_id": site_id}).raise_for_status().json()[resource]
            assert len(rows) == count
            assert {row["model"] for row in rows} == models
            assert all(row["vendor"] == "tachyon" and row["enabled"] == 1
                       and row["firmware_version"] == "1.0.0" and row["tower_site_id"] == site_id
                       for row in rows)


@pytest.mark.parametrize("prior_ordinal,limit", [(0, 30), (1, 90), (2, None)])
def test_ramp_counts_used_artifact_windows(manager, admin_client, prior_ordinal, limit):
    add_image(admin_client)
    now = datetime.now(ZoneInfo("UTC"))
    open_window(admin_client, now)
    with sqlite3.connect(manager.db_path) as database:
        seed_ap(database, "192.0.2.10")
        if prior_ordinal:
            database.execute(
                "INSERT INTO firmware_window_timing(family, target_sha256, ordinal, last_window_key, cutoff_utc) "
                "VALUES ('tna-30x', ?, ?, ?, ?)",
                (hashlib.sha256(CONTENT + IMAGE.encode()).hexdigest(), prior_ordinal,
                 key(now.date() - timedelta(days=1)), (now - timedelta(days=1)).isoformat()),
            )
    window = preview(admin_client)
    assert window["ramp_ordinal"] == prior_ordinal + 1
    assert window["ramp_limit_minutes"] == limit
    cutoff = datetime.fromisoformat(window["cutoff_utc"])
    if limit is None:
        assert cutoff == datetime.fromisoformat(window["window_end"]) - timedelta(minutes=15)
    else:
        assert cutoff == datetime.fromisoformat(window["window_start"]) + timedelta(minutes=limit)



def test_restart_and_ramp_edit_keep_an_expired_cutoff(target, admin_password):
    with target.start() as running, running.client() as client:
        complete_setup(client, admin_password)
        login(client, "admin", admin_password)
        add_image(client)
        now = datetime.now(ZoneInfo("UTC"))
        cutoff = now.replace(minute=0, second=0, microsecond=0) - timedelta(seconds=1)
        open_window(client, now)
        with sqlite3.connect(running.db_path) as database:
            seed_ap(database, "192.0.2.10")
            database.execute(
                "INSERT INTO firmware_window_timing(family, target_sha256, ordinal, last_window_key, cutoff_utc) "
                "VALUES ('tna-30x', ?, 1, ?, ?)",
                (hashlib.sha256(CONTENT + IMAGE.encode()).hexdigest(), key(now.date()), cutoff.isoformat()),
            )
        prior = preview(client)
        assert datetime.fromisoformat(prior["cutoff_utc"]) == cutoff
        assert prior["devices"][0]["deferral_reason"] == "cutoff_reached"

    with target.start() as running, running.client() as client:
        login(client, "admin", admin_password)
        client.put("/api/settings", json={"firmware_window_ramp_minutes": "[120]"}).raise_for_status()
        current = preview(client)
        assert current["cutoff_utc"] == prior["cutoff_utc"]
        assert current["ramp_ordinal"] == 1
        assert current["devices"][0]["deferral_reason"] == "cutoff_reached"
