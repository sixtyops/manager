"""Check Tachyon backup history, alerts and rollback through Manager's API."""

import json
import secrets
import sqlite3
import sys
import time
from concurrent.futures import ThreadPoolExecutor
from contextlib import closing, contextmanager
from dataclasses import replace
from datetime import datetime, timedelta, timezone
from http.server import BaseHTTPRequestHandler, HTTPServer
from pathlib import Path
from threading import Thread

import pytest
from cryptography.fernet import Fernet

from .auth import complete_setup, login
from .backup_clock import with_backup_clock
from .fakes import serve_fake_devices
from .fakes.tachyon_backup import BackupTachyon
from .test_backup_config import (
    backup_handler, backup_operator, finished_backup, register_and_verify, setup_site, start_backup,
)

SCRUB_ISSUE = "https://github.com/sixtyops/manager/issues/1064"
BACKUP_ISSUE = "https://github.com/sixtyops/manager/issues/1097"


class UnscrubbedConfig(AssertionError):
    pass


class MissingBackupAlert(AssertionError):
    pass


@pytest.fixture
def radio_wire(target):
    fake = BackupTachyon()
    handler = backup_handler(fake, "ap", lambda: None) if target.name == "rust" else fake.handler()
    with serve_fake_devices({fake.ip: handler}) as fingerprint:
        yield fake, fingerprint


@pytest.fixture
def radio(radio_wire):
    device, _ = radio_wire
    return device


@contextmanager
def registered(target, radio, password, *, fingerprint=None):
    with target.start(fake_device_ips=(radio.ip,)) as manager, manager.client() as client:
        complete_setup(client, password)
        login(client, "admin", password)
        if target.name == "rust":
            site = setup_site(client)
            with backup_operator(client, manager, password) as operator:
                register_and_verify(client, operator, radio.ip, fingerprint, site)
            yield manager, client
            return
        settings = client.put("/api/settings", json={"timezone": "UTC"})
        assert settings.status_code == 200
        added = client.post("/api/aps", data={
            "ip": radio.ip, "username": "admin", "password": "fake-password",
        })
        assert added.status_code == 200
        yield manager, client


def backup(client, ip, *, operation=None):
    if operation is not None:
        result = finished_backup(client, start_backup(client, ip, operation))
        assert result["success"] is True and result["changed"] is True, result
        return result["id"]
    response = client.post(f"/api/configs/{ip}/poll")
    assert response.status_code == 200
    assert response.json()["success"] is True
    latest = client.get(f"/api/configs/{ip}/latest")
    assert latest.status_code == 200
    return latest.json()["id"]


def wait_for(read, matches, *, seconds=5):
    deadline = time.monotonic() + seconds
    result = read()
    while not matches(result) and time.monotonic() < deadline:
        time.sleep(0.05)
        result = read()
    return result


def test_backup_retention_prunes_oldest_versions(target, admin_password, radio_wire):
    limit = 50
    device, fingerprint = radio_wire
    if target.name == "rust":
        target, backup_clock = with_backup_clock(target)
    else:
        clock = target.work_dir / "maintenance-clock"
        launcher = Path(__file__).with_name("maintenance_clock.py")
        clock.write_text("0")
        target = replace(target, start_command=[
            sys.executable, str(launcher), "{host}", "{port}", str(clock),
        ])

    with registered(target, device, admin_password, fingerprint=fingerprint) as (_, client):
        endpoint = f"/api/configs/{device.ip}"
        versions = []
        for version in range(limit + 2):
            device.config.setdefault("system", {})["name"] = f"backup-version-{version}"
            operation = f"version-{version}" if target.name == "rust" else None
            versions.append(backup(client, device.ip, operation=operation))
        assert len(set(versions)) == limit + 2

        if target.name == "python":
            advanced_clock = clock.with_suffix(".next")
            advanced_clock.write_text("3601")
            advanced_clock.replace(clock)

        else:
            assert client.get(f"{endpoint}/poll/version-0").json()["id"] == versions[0]
            assert client.get(f"{endpoint}/snapshot/{versions[0]}").status_code == 200
            backup_clock.advance(timedelta(days=1))

        history = wait_for(lambda: client.get(endpoint, params={"limit": limit + 2}),
                           lambda response: len(response.json()["history"]) == limit)
        assert history.status_code == 200
        assert [entry["id"] for entry in history.json()["history"]] == list(reversed(versions[-limit:]))
        for snapshot_id in versions[:2]:
            assert client.get(f"{endpoint}/snapshot/{snapshot_id}").status_code == 404
        if target.name == "rust":
            assert client.get(f"{endpoint}/poll/version-0").status_code == 404


@pytest.mark.known_bug(
    reason="Python stores password hashes and includes their values in config diffs.",
    issue=SCRUB_ISSUE,
    raises=UnscrubbedConfig,
)
def test_backup_scrubs_stored_password_but_diff_reports_change(target, admin_password, radio_wire):
    device, fingerprint = radio_wire
    markers = [f"$1$fixture${secrets.token_hex(11)}" for _ in range(2)]
    with registered(target, device, admin_password, fingerprint=fingerprint) as (manager, client):
        ids = []
        for index, marker in enumerate(markers):
            device.config["system"] = {"users": [{"username": "test-user", "password": marker}]}
            operation = f"scrub-{index}" if target.name == "rust" else None
            ids.append(backup(client, device.ip, operation=operation))
        assert ids[0] != ids[1]
        endpoint = f"/api/configs/{device.ip}"
        diff = client.get(f"{endpoint}/diff", params={"a": ids[0], "b": ids[1]})
        assert diff.status_code == 200
        delta = diff.json()
        assert delta["identical"] is False
        assert any("password" in line for line in delta["diff_lines"])

        if target.name == "python":
            # Check storage because an API can redact a value that remains on disk.
            key = (manager.db_path.parent / ".encryption_key").read_bytes().strip()
            with closing(sqlite3.connect(f"{manager.db_path.as_uri()}?mode=ro", uri=True)) as db:
                stored = [
                    Fernet(key).decrypt(row[0].encode()).decode()
                    for row in db.execute("SELECT config_json FROM device_configs WHERE id IN (?, ?)", ids)
                ]
        else:
            stored = []
            for snapshot_id in ids:
                snapshot = client.get(f"{endpoint}/snapshot/{snapshot_id}")
                assert snapshot.status_code == 200
                stored.append(snapshot.text)
        assert len(stored) == 2
        if any(marker in content for marker in markers for content in [*stored, diff.text]):
            raise UnscrubbedConfig("A snapshot or diff exposes a fixture password hash.")


@contextmanager
def webhook_receiver():
    events = []

    class Receiver(BaseHTTPRequestHandler):
        def log_message(self, *_args):
            pass

        def do_POST(self):
            events.append(json.loads(self.rfile.read(int(self.headers["Content-Length"]))))
            self.send_response(204)
            self.end_headers()

    with HTTPServer(("127.0.0.1", 0), Receiver) as server:
        thread = Thread(target=server.serve_forever, kwargs={"poll_interval": 0.05})
        thread.start()
        try:
            yield f"http://127.0.0.1:{server.server_port}/", events
        finally:
            server.shutdown()
            thread.join()


def configure_webhook(client, url):
    settings = client.put("/api/settings", json={
        "webhook_enabled": "true",
        "webhook_url": url,
        "webhook_events": "test,config_backup_failed,config_backup_stale",
    })
    assert settings.status_code == 200
    probe = client.post("/api/webhooks/test")
    assert probe.status_code == 200
    assert probe.json()["success"] is True


def assert_backup_alert(client, events, ip, reason):
    event = f"config_backup_{reason}"
    action = f"config.backup.{reason}"

    def matching_alerts():
        return [entry for entry in events if entry["event"] == event and entry["data"]["ip"] == ip]

    def audit_rows():
        audit = client.get("/api/audit-log", params={"action": action})
        assert audit.status_code == 200
        return [entry for entry in audit.json()["entries"] if entry["target_id"] == ip]

    alerts = wait_for(matching_alerts, lambda entries: len(entries) >= 2, seconds=2)
    rows = audit_rows()
    if not alerts and not rows:
        raise MissingBackupAlert("Manager sent no backup alert and recorded no audit entry.")
    assert len(alerts) == 1
    assert len(rows) == 1
    assert rows[0]["action"] == action
    assert rows[0]["result"]
    assert rows[0]["actor"]


@pytest.mark.known_bug(
    reason="Python does not send an alert or record an audit entry for a failed backup.",
    issue=BACKUP_ISSUE,
    raises=MissingBackupAlert,
)
def test_failed_backup_sends_one_alert_and_audit_row(target, admin_password, radio):
    with webhook_receiver() as (url, events), registered(target, radio, admin_password) as (_, client):
        configure_webhook(client, url)
        snapshot_id = backup(client, radio.ip)
        radio.config_status = 503
        for _ in range(2):
            failed = client.post(f"/api/configs/{radio.ip}/poll")
            assert failed.status_code == 502
        latest = client.get(f"/api/configs/{radio.ip}/latest")
        assert latest.status_code == 200
        assert latest.json()["id"] == snapshot_id
        assert_backup_alert(client, events, radio.ip, "failed")


@pytest.mark.known_bug(
    reason="Python does not send an alert or record an audit entry for a stale backup.",
    issue=SCRUB_ISSUE,
    raises=MissingBackupAlert,
)
def test_backup_stale_over_48_hours_sends_one_alert_and_audit_row(target, admin_password, radio):
    with webhook_receiver() as (url, events):
        with registered(target, radio, admin_password) as (_, client):
            configure_webhook(client, url)
            snapshot_id = backup(client, radio.ip)

        old = datetime.now(timezone.utc).replace(tzinfo=None) - timedelta(hours=49)
        with closing(sqlite3.connect(target.db_path)) as db, db:
            # The API has no way to set the age of an existing snapshot.
            updated = db.execute(
                "UPDATE device_configs SET fetched_at = ? WHERE id = ?", (old.isoformat(), snapshot_id),
            )
            assert updated.rowcount == 1
            db.execute(
                "INSERT OR REPLACE INTO settings (key, value) VALUES ('last_config_poll_at', ?)",
                (old.isoformat(),),
            )

        radio.config["system"] = {"name": "after-stale-backup"}
        with target.start(fake_device_ips=(radio.ip,)) as manager, manager.client() as client:
            login(client, "admin", admin_password)
            latest = wait_for(lambda: client.get(f"/api/configs/{radio.ip}/latest"),
                              lambda response: response.json().get("id") != snapshot_id)
            assert latest.status_code == 200
            assert latest.json()["id"] != snapshot_id
            assert_backup_alert(client, events, radio.ip, "stale")


def test_rollback_refuses_missing_foreign_empty_and_corrupt_snapshots(target, admin_password, radio):
    with registered(target, radio, admin_password) as (manager, client):
        endpoint = f"/api/config-push/rollback/{radio.ip}"
        missing = client.post(endpoint)
        assert missing.status_code == 400
        assert missing.json()["detail"] == "No previous config snapshot available for rollback"

        snapshot_id = backup(client, radio.ip)
        foreign = client.post("/api/config-push/rollback/127.0.0.2", json={"config_id": snapshot_id})
        assert foreign.status_code == 404
        assert foreign.json()["detail"] == "Config snapshot not found for this device"

        # Inject data corruption that a normal config poll cannot store.
        for value, problem in [("", "empty"), ("{", "corrupt")]:
            with closing(sqlite3.connect(manager.db_path)) as db, db:
                db.execute("UPDATE device_configs SET config_json = ? WHERE id = ?", (value, snapshot_id))
            refusal = client.post(endpoint, json={"config_id": snapshot_id})
            assert refusal.status_code == 400
            assert refusal.json()["detail"] == f"Target config snapshot is {problem}"

        radio.config["system"] = {"name": "before-device-removal"}
        snapshot_id = backup(client, radio.ip)
        assert client.delete(f"/api/aps/{radio.ip}").status_code == 200
        unmanaged = client.post(endpoint, json={"config_id": snapshot_id})
        assert unmanaged.status_code == 404
        assert unmanaged.json()["detail"] == "Device not found"
        assert radio.writes == []


def test_rollback_refuses_unauthorized_or_unprotected_writes(target, admin_password, radio):
    with registered(target, radio, admin_password) as (manager, client):
        snapshot_id = backup(client, radio.ip)
        endpoint = f"/api/config-push/rollback/{radio.ip}"
        body = {"config_id": snapshot_id}

        password = secrets.token_urlsafe(24)
        created = client.post("/api/users", json={"username": "viewer", "password": password, "role": "viewer"})
        assert created.status_code == 200
        with manager.client() as viewer:
            login(viewer, "viewer", password)
            assert viewer.post(endpoint, json=body).status_code == 403

        radio.reject_login = True
        refused_login = client.post(endpoint, json=body)
        assert refused_login.status_code == 502
        assert refused_login.json()["detail"] == "Login failed: Invalid credentials"

        radio.reject_login = False
        radio.config_status = 503
        refusal = client.post(endpoint, json=body)
        assert refusal.status_code == 409
        assert refusal.json()["detail"]["code"] == "safety_snapshot_failed"
        assert radio.writes == []


def test_rollback_refuses_a_concurrent_write_and_stops_after_dry_run_rejection(target, admin_password, radio):
    with registered(target, radio, admin_password) as (manager, client), manager.client() as other:
        login(other, "admin", admin_password)
        endpoint = f"/api/config-push/rollback/{radio.ip}"
        body = {"config_id": backup(client, radio.ip)}
        radio.release_dry_run.clear()
        with ThreadPoolExecutor(max_workers=1) as pool:
            first = pool.submit(client.post, endpoint, json=body)
            try:
                assert radio.dry_run_started.wait(timeout=2)
                busy = other.post(endpoint, json=body)
                assert busy.status_code == 409
                assert busy.json()["detail"]["code"] == "config_change_in_progress"
            finally:
                radio.release_dry_run.set()
            rejected = first.result()
        assert rejected.status_code == 400
        assert rejected.json()["detail"].startswith("Rollback dry-run rejected:")
        assert radio.writes == ["dry_run=true"]
