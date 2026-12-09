"""Black-box recovery-key and uncertain-write recovery contracts."""

import sqlite3
from base64 import urlsafe_b64decode
from concurrent.futures import ThreadPoolExecutor
from contextlib import closing, contextmanager
from dataclasses import replace
from pathlib import Path
from tempfile import TemporaryDirectory
from threading import Event

import pytest
from cryptography.fernet import Fernet, InvalidToken

from acceptance.auth import complete_setup, login

ISSUE_RECOVERY = "https://github.com/sixtyops/manager/issues/1083"
ISSUE_LEASE = "https://github.com/sixtyops/manager/issues/1077"

MISSING_KEY = "Supply this installation's recovery key."
WRONG_KEY = "Check the recovery key and backup integrity."


class RecoveryAPIUnavailable(RuntimeError):
    pass


def save_markers(client, *, start=0, count=3):
    markers = {}
    for number in range(start, start + count):
        marker = f"acceptance-secret-marker-7f31-{number}"
        response = client.post(
            "/api/secrets", json={"name": f"device-password-{number}", "value": marker}
        )
        assert response.status_code == 201
        markers[response.json()["secret_id"]] = marker
    assert len(markers) == count
    return markers


def read_markers(client, markers):
    for secret_id, marker in markers.items():
        response = client.get(f"/api/secrets/{secret_id}")
        assert response.status_code == 200
        if response.json()["value"] != marker:
            pytest.fail("A stored secret did not match its synthetic marker.", pytrace=False)


def assert_redacted(content, markers):
    if any(marker.encode() in content for marker in markers.values()):
        pytest.fail("A public response exposed a synthetic secret marker.", pytrace=False)


def rotate(client, data_key):
    response = client.post("/api/recovery/rotate", json={"new_key": data_key.decode("ascii")})
    assert response.status_code == 200
    assert response.json()["status"] == "complete"


def download_backup(client):
    backup = client.post("/api/backups", json={})
    assert backup.status_code == 201
    backup_id = backup.json()["backup_id"]
    exported = client.get(f"/api/backups/{backup_id}/download")
    assert exported.status_code == 200
    return backup_id, exported.content


def decrypt_markers(backup, data_key, markers):
    cipher = Fernet(data_key)
    expected = {marker.encode() for marker in markers.values()}
    assert_redacted(backup, markers)
    if data_key in backup or urlsafe_b64decode(data_key) in backup:
        pytest.fail("The database backup exposed a data key.", pytrace=False)
    with TemporaryDirectory(prefix="manager-recovery-backup-") as directory:
        path = Path(directory, "backup.db")
        path.write_bytes(backup)
        with closing(sqlite3.connect(f"{path.as_uri()}?immutable=1", uri=True)) as db:
            found = decrypt_sqlite_fields(db, cipher, expected)
    return len(found)


def decrypt_sqlite_fields(db, cipher, expected):
    found = set()
    db.execute("PRAGMA trusted_schema = OFF")
    tables = db.execute(
        "SELECT name FROM pragma_table_list WHERE type = 'table' AND schema = 'main'"
    )
    for (name,) in tables:
        table = name.replace('"', '""')
        for row in db.execute(f'SELECT * FROM main."{table}"'):
            for field in row:
                if isinstance(field, str):
                    field = field.encode()
                if not isinstance(field, bytes):
                    continue
                try:
                    plaintext = cipher.decrypt(field)
                except InvalidToken:
                    continue
                if plaintext in expected:
                    found.add(plaintext)
    return found


@contextmanager
def poll_health(manager):
    first_probe = Event()
    stop = Event()

    def poll():
        with manager.client() as client:
            while True:
                try:
                    assert client.get("/healthz").status_code == 200
                finally:
                    first_probe.set()
                if stop.wait(0.01):
                    assert client.get("/healthz").status_code == 200
                    return

    with ThreadPoolExecutor(max_workers=1) as executor:
        worker = executor.submit(poll)
        try:
            assert first_probe.wait(5), "The health poller did not start."
            if worker.done():
                worker.result()
            yield
        finally:
            stop.set()
            worker.result()


def reject_restore(client, backup_id, key_fields, message, markers):
    response = client.post("/api/recovery/restore", json={"backup_id": backup_id, **key_fields})
    assert response.status_code == 400
    if response.json()["message"] != message:
        pytest.fail("Restore returned the wrong recovery error.", pytrace=False)
    assert_redacted(response.content, markers)


@pytest.fixture
def recovery_source(manager, admin_password):
    with manager.client() as client:
        complete_setup(client, admin_password)
        login(client, "admin", admin_password)
        setup = client.post("/api/recovery/setup", json={})
        if setup.status_code == 404:
            raise RecoveryAPIUnavailable("The recovery key setup API is absent.")
        assert setup.status_code == 201
        recovery_key = setup.json()["recovery_key"]
        verified = client.post("/api/recovery/verify", json={"recovery_key": recovery_key})
        assert verified.status_code == 200
        yield client, recovery_key


@pytest.mark.known_bug(
    reason="Python has no recovery key setup or live data key rotation.",
    issue=ISSUE_RECOVERY,
    raises=RecoveryAPIUnavailable,
)
def test_rotation_reencrypts_every_secret_without_downtime(manager, recovery_source):
    client, _ = recovery_source
    old_data_key = Fernet.generate_key()
    new_data_key = Fernet.generate_key()
    rotate(client, old_data_key)
    markers = save_markers(client)
    _, before = download_backup(client)
    # The secret API does not expose ciphertext. Inspect only the public DB backup.
    assert decrypt_markers(before, old_data_key, markers) == len(markers)

    with poll_health(manager):
        rotate(client, new_data_key)

    read_markers(client, markers)
    _, after = download_backup(client)
    assert decrypt_markers(after, new_data_key, markers) == len(markers)
    assert decrypt_markers(after, old_data_key, markers) == 0


@pytest.mark.known_bug(
    reason="Python has no recovery key setup or staged restore of an encrypted database backup.",
    issue=ISSUE_RECOVERY,
    raises=RecoveryAPIUnavailable,
)
def test_backup_alone_cannot_recover_secrets(target, recovery_source, admin_password):
    source, recovery_key = recovery_source
    retired_data_key = Fernet.generate_key()
    rotate(source, retired_data_key)
    markers = save_markers(source)
    rotate(source, Fernet.generate_key())
    assert source.put("/api/settings", json={"temperature_unit": "f"}).status_code == 200
    source_backup_id, backup = download_backup(source)
    assert_redacted(backup, markers)
    if recovery_key.encode() in backup:
        pytest.fail("The database backup exposed its recovery key.", pytrace=False)

    old_store = markers | save_markers(source, start=len(markers), count=1)
    wrong_key = {"recovery_key": retired_data_key.decode("ascii")}
    reject_restore(source, source_backup_id, wrong_key, WRONG_KEY, old_store)
    read_markers(source, old_store)
    audit = source.get("/api/audit")
    assert audit.status_code == 200
    assert_redacted(audit.content, old_store)
    recovery_rows = [row for row in audit.json()["items"] if row["action"] == "recovery_restore"]
    assert recovery_rows
    assert all(row.get("result") and row.get("actor") for row in recovery_rows)

    restore_workspace = target.work_dir / "restore"
    restore_workspace.mkdir()
    restore_target = replace(target, work_dir=restore_workspace)
    with restore_target.start() as manager, manager.client() as client:
        complete_setup(client, admin_password)
        login(client, "admin", admin_password)
        saved = client.put("/api/settings", json={"temperature_unit": "c"})
        assert saved.status_code == 200
        uploaded = client.post(
            "/api/backups",
            files={"backup": ("backup.db", backup, "application/vnd.sqlite3")},
        )
        assert uploaded.status_code == 201
        backup_id = uploaded.json()["backup_id"]

        for key_fields, message in (
            ({}, MISSING_KEY),
            (wrong_key, WRONG_KEY),
        ):
            reject_restore(client, backup_id, key_fields, message, markers)
            for secret_id in markers:
                unreadable = client.get(f"/api/secrets/{secret_id}")
                assert unreadable.status_code in {404, 423}
                assert_redacted(unreadable.content, markers)
            listing = client.get("/api/secrets")
            assert listing.status_code in {200, 423}
            assert_redacted(listing.content, markers)
            settings = client.get("/api/settings")
            assert settings.status_code == 200
            assert settings.json()["settings"]["temperature_unit"] == "c"

        restored = client.post(
            "/api/recovery/restore", json={"backup_id": backup_id, "recovery_key": recovery_key}
        )
        assert restored.status_code == 200
        assert restored.json()["status"] == "complete"
        assert_redacted(restored.content, markers)
        login(client, "admin", admin_password)
        read_markers(client, markers)


@pytest.mark.skip(
    reason=f"Pending {ISSUE_LEASE}: the issue and test map do not define the exact "
    "state, lease_generation, or stage after lease expiry and restart.",
)
def test_queue_lease_restart():
    pass


@pytest.mark.known_bug(
    reason="Python has no recovery key setup or secret store redaction contract.",
    issue=ISSUE_RECOVERY,
    raises=RecoveryAPIUnavailable,
)
def test_secret_store_redaction(recovery_source):
    client, _ = recovery_source
    markers = save_markers(client)
    backup = client.post("/api/backups", json={})
    assert backup.status_code == 201
    backup_id = backup.json()["backup_id"]

    for secret_id in markers:
        responses = [
            client.get(f"/api/snapshots/{secret_id}"),
            client.get(f"/api/diffs/{secret_id}"),
            client.post("/api/config-jobs/preview", json={"secret_id": secret_id}),
        ]
        for response in responses:
            assert response.status_code < 500
            assert_redacted(response.content, markers)

    for path in ("/api/logs", f"/api/backups/{backup_id}/download"):
        response = client.get(path)
        assert response.status_code < 500
        assert_redacted(response.content, markers)
