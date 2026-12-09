"""Black-box recovery-key and uncertain-write recovery contracts."""

import json
import secrets
import sqlite3
from base64 import b64encode, urlsafe_b64decode
from concurrent.futures import ThreadPoolExecutor
from contextlib import closing, contextmanager
from dataclasses import replace
from pathlib import Path
from tempfile import TemporaryDirectory
from threading import Event

import pytest
from cryptography.fernet import Fernet, InvalidToken

from acceptance.auth import complete_setup, login
from acceptance.fakes.server import serve_fake_devices
from acceptance.fakes.tachyon import FakeTachyon

ISSUE_RECOVERY = "https://github.com/sixtyops/manager/issues/1083"
ISSUE_LEASE = "https://github.com/sixtyops/manager/issues/1077"

MISSING_KEY = "Supply this installation's recovery key."
WRONG_KEY = "Check the recovery key and backup integrity."
DEVICE_IP = "127.0.0.1"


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


def use_markers(client, markers):
    for secret_id, marker in markers.items():
        config_read = Event()
        token = f"token={secrets.token_urlsafe(24)}"
        handler = FakeTachyon(DEVICE_IP).handler()

        class RecoveryDevice(handler):
            def do_POST(self):
                if self.path != "/cgi.lua/login":
                    self.send_error(404)
                    return
                body = json.loads(self.rfile.read(int(self.headers["Content-Length"])))
                if body.get("username") != "admin" or body.get("password") != marker:
                    self.send_error(401)
                    return
                self.reply(b"{}", cookie=f"{token}; Path=/")

            def do_GET(self):
                if self.headers.get("Cookie") != token:
                    self.send_error(401)
                    return
                if self.path == "/cgi.lua/config":
                    config_read.set()
                super().do_GET()

        with serve_fake_devices({DEVICE_IP: RecoveryDevice}):
            added = client.post(
                "/api/aps", data={"ip": DEVICE_IP, "username": "admin", "secret_id": secret_id}
            )
            assert added.status_code == 200
            polled = client.post(f"/api/configs/{DEVICE_IP}/poll")
            assert polled.status_code == 200
            assert polled.json()["success"] is True
            assert config_read.is_set()


def assert_redacted(content, markers):
    if any(marker.encode() in content for marker in markers.values()):
        pytest.fail("A public response exposed a synthetic secret marker.", pytrace=False)


def assert_key_absent(content, encoded_key):
    raw = urlsafe_b64decode(encoded_key)
    variants = (
        raw,
        encoded_key.encode().rstrip(b"="),
        b64encode(raw).rstrip(b"="),
        raw.hex().encode(),
        raw.hex().upper().encode(),
    )
    if any(variant in content for variant in variants):
        pytest.fail("A response exposed unwrapped key material.", pytrace=False)


def rotate(client, operation_id=None):
    body = {} if operation_id is None else {"operation_id": operation_id}
    response = client.post("/api/recovery/rotate", json=body)
    assert response.status_code == 200
    assert "no-store" in response.headers["cache-control"].lower()
    result = response.json()
    assert result["status"] == "complete"
    return result


def download_backup(client):
    backup = client.post("/api/backups", json={})
    assert backup.status_code == 201
    backup_id = backup.json()["backup_id"]
    exported = client.get(f"/api/backups/{backup_id}/download")
    assert exported.status_code == 200
    return backup_id, exported.content


@contextmanager
def backup_database(backup):
    with TemporaryDirectory(prefix="manager-recovery-backup-") as directory:
        path = Path(directory, "backup.db")
        path.write_bytes(backup)
        with closing(sqlite3.connect(f"{path.as_uri()}?immutable=1", uri=True)) as db:
            db.execute("PRAGMA trusted_schema = OFF")
            yield db


def encrypted_versions(backup):
    with backup_database(backup) as db:
        rows = db.execute("SELECT secret_id, version, generation, ciphertext FROM secret_versions")
        return {(secret_id, version): (generation, ciphertext)
                for secret_id, version, generation, ciphertext in rows}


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
    response = client.post("/api/recovery/restore/validate", json={"backup_id": backup_id, **key_fields})
    if response.status_code != 400:
        pytest.fail(f"Expected 400 from backup validation, got {response.status_code}.", pytrace=False)
    if response.json()["message"] != message:
        pytest.fail("Restore returned the wrong recovery error.", pytrace=False)
    assert_redacted(response.content, markers)


@pytest.fixture
def recovery_source(target, admin_password):
    with target.start(fake_device_ips=(DEVICE_IP,)) as manager, manager.client() as client:
        complete_setup(client, admin_password)
        login(client, "admin", admin_password)
        setup = client.post("/api/recovery/setup", json={})
        if setup.status_code == 404:
            raise RecoveryAPIUnavailable("The recovery key setup API is absent.")
        assert setup.status_code == 201
        recovery_key = setup.json()["recovery_key"]
        verified = client.post("/api/recovery/verify", json={"recovery_key": recovery_key})
        assert verified.status_code == 200
        yield manager, client, recovery_key


@pytest.mark.known_bug(
    reason="Python has no recovery key setup API.",
    issue=ISSUE_RECOVERY,
    raises=RecoveryAPIUnavailable,
)
def test_verified_secret_survives_restart_and_exports_encrypted(target, admin_password):
    with target.start() as manager, manager.client() as client:
        complete_setup(client, admin_password)
        login(client, "admin", admin_password)
        probe = {"name": "before-verify", "value": "test-value"}
        before_setup = client.post("/api/secrets", json=probe)
        setup = client.post("/api/recovery/setup", json={})
        if setup.status_code == 404:
            raise RecoveryAPIUnavailable("The recovery key setup API is absent.")
        assert setup.status_code == 201
        assert "no-store" in setup.headers["cache-control"].lower()
        recovery_key = setup.json()["recovery_key"]
        assert before_setup.status_code in {409, 423}
        assert client.post("/api/secrets", json=probe).status_code in {409, 423}
        assert client.post("/api/backups", json={}).status_code in {409, 423}
        for verified in (False, True):
            if verified:
                response = client.post("/api/recovery/verify", json={"recovery_key": recovery_key})
                assert response.status_code == 200
                assert_key_absent(response.content, recovery_key)
            repeated = client.post("/api/recovery/setup", json={})
            assert repeated.status_code == 409
            if recovery_key.encode() in repeated.content:
                pytest.fail("Setup returned the recovery key again.", pytrace=False)
        markers = save_markers(client, count=1)
        assert_recovery_routes_require_admin(manager, client)

    with target.start() as manager, manager.client() as client:
        login(client, "admin", admin_password)
        assert client.get("/api/recovery/status").json()["status"] == "verified"
        _, backup = download_backup(client)

    assert_redacted(backup, markers)
    assert_key_absent(backup, recovery_key)
    with backup_database(backup) as db:
        (wrapped_keyring,) = db.execute("SELECT wrapped_keyring FROM recovery_keyring").fetchone()
    keyring = json.loads(Fernet(recovery_key).decrypt(wrapped_keyring))
    versions = encrypted_versions(backup)
    assert {secret_id for secret_id, _ in versions} == set(markers)
    for data_key in keyring["keys"]:
        assert_key_absent(backup, data_key)
    for (secret_id, _), (generation, ciphertext) in versions.items():
        assert generation == keyring["generation"]
        if not any(
            opens_secret(data_key, ciphertext, markers[secret_id])
            for data_key in keyring["keys"]
        ):
            pytest.fail("The saved recovery key did not unlock the exported secret.", pytrace=False)


def assert_recovery_routes_require_admin(manager, admin):
    password = secrets.token_urlsafe(24)
    assert admin.post("/api/users", json={
        "username": "viewer", "role": "viewer", "password": password,
    }).status_code == 200
    with manager.client() as client:
        for status in (401, 403):
            for path in (
                "/api/recovery/setup", "/api/recovery/verify", "/api/recovery/rotate",
                "/api/secrets", "/api/backups",
            ):
                assert client.post(path, json={}).status_code == status
            for path in ("/api/recovery/status", "/api/backups/1/download"):
                assert client.get(path).status_code == status
            if status == 401:
                login(client, "viewer", password)


@pytest.mark.known_bug(
    reason="Python has no recovery key setup API.",
    issue=ISSUE_RECOVERY,
    raises=RecoveryAPIUnavailable,
)
def test_verified_secret_survives_restart_for_device_use(target, admin_password):
    with target.start(fake_device_ips=(DEVICE_IP,)) as manager, manager.client() as client:
        complete_setup(client, admin_password)
        login(client, "admin", admin_password)
        setup = client.post("/api/recovery/setup", json={})
        if setup.status_code == 404:
            raise RecoveryAPIUnavailable("The recovery key setup API is absent.")
        assert setup.status_code == 201
        response = client.post("/api/recovery/verify", json={"recovery_key": setup.json()["recovery_key"]})
        assert response.status_code == 200
        markers = save_markers(client, count=1)

    with target.start(fake_device_ips=(DEVICE_IP,)) as manager, manager.client() as client:
        login(client, "admin", admin_password)
        use_markers(client, markers)


def opens_secret(data_key, ciphertext, marker):
    try:
        plaintext = Fernet(data_key).decrypt(ciphertext)
    except InvalidToken:
        return False
    return plaintext.endswith(marker.encode())


@pytest.mark.known_bug(
    reason="Python has no recovery key setup or live data key rotation.",
    issue=ISSUE_RECOVERY,
    raises=RecoveryAPIUnavailable,
)
def test_rotation_reencrypts_every_secret_without_downtime(recovery_source):
    manager, client, _ = recovery_source
    markers = save_markers(client)
    use_markers(client, markers)
    _, before = download_backup(client)
    before_versions = encrypted_versions(before)
    assert {secret_id for secret_id, _ in before_versions} == set(markers)

    with poll_health(manager):
        rotate(client)

    use_markers(client, markers)
    _, after = download_backup(client)
    assert_reencrypted(before, after, markers)


def assert_reencrypted(before, after, markers):
    assert_redacted(before, markers)
    assert_redacted(after, markers)
    before_versions, after_versions = encrypted_versions(before), encrypted_versions(after)
    assert before_versions.keys() == after_versions.keys()
    for version, (old_generation, old_ciphertext) in before_versions.items():
        new_generation, new_ciphertext = after_versions[version]
        assert new_generation > old_generation
        if new_ciphertext == old_ciphertext:
            pytest.fail("Rotation left a ciphertext unchanged.", pytrace=False)


@pytest.mark.known_bug(
    reason="Python has no recovery key setup or live data key rotation.",
    issue=ISSUE_RECOVERY,
    raises=RecoveryAPIUnavailable,
)
def test_online_rotation_survives_restart(target, admin_password):
    with target.start() as manager, manager.client() as client:
        complete_setup(client, admin_password)
        login(client, "admin", admin_password)
        setup = client.post("/api/recovery/setup", json={})
        if setup.status_code == 404:
            raise RecoveryAPIUnavailable("The recovery key setup API is absent.")
        assert setup.status_code == 201
        recovery_key = setup.json()["recovery_key"]
        assert client.post(
            "/api/recovery/verify", json={"recovery_key": recovery_key}
        ).status_code == 200
        markers = save_markers(client, count=17)
        secret_id = next(iter(markers))
        pending = "acceptance-rotation-pending-marker"
        response = client.post("/api/secrets", json={"name": secret_id, "value": pending})
        assert response.status_code == 201
        assert_redacted(response.content, {secret_id: pending})
        assert response.json()["version"] == 2
        _, before = download_backup(client)

        rejected = client.post("/api/recovery/rotate", json={"operation_id": 1, "new_key": "invalid"})
        assert rejected.status_code == 400
        result = rotate(client)
        if set(result) != {"status", "operation_id", "generation"}:
            pytest.fail("Rotation returned fields beyond the committed result.", pytrace=False)
        assert result["generation"] == 2

    with target.start() as manager, manager.client() as client:
        login(client, "admin", admin_password)
        status = client.get("/api/recovery/status")
        assert status.status_code == 200
        operation_id = status.json()["rotation_operation_id"]
        assert operation_id == result["operation_id"]
        if rotate(client, operation_id) != result:
            pytest.fail("Replay did not return the committed rotation result.", pytrace=False)
        _, after = download_backup(client)

    assert_reencrypted(before, after, markers)
    versions = {(name, 1): marker for name, marker in markers.items()}
    versions[secret_id, 2] = pending
    previous_keys = assert_export_opens(before, recovery_key, 1, versions)
    current_keys = assert_export_opens(after, recovery_key, 2, versions)
    if previous_keys & current_keys:
        pytest.fail("The current keyring still contains a retired data key.", pytrace=False)

    with backup_database(after) as db:
        events = db.execute(
            "SELECT action, actor, target FROM audit_events "
            "WHERE action = 'recovery.rotation_completed'"
        ).fetchall()
    assert events == [("recovery.rotation_completed", "admin", "2")]


def assert_export_opens(backup, recovery_key, generation, versions):
    assert_key_absent(backup, recovery_key)
    assert_redacted(backup, versions)
    with backup_database(backup) as db:
        (wrapped,) = db.execute("SELECT wrapped_keyring FROM recovery_keyring").fetchone()
    try:
        keyring = json.loads(Fernet(recovery_key).decrypt(wrapped))
    except InvalidToken:
        pytest.fail("The saved recovery key did not unlock the export.", pytrace=False)
    assert keyring["generation"] == generation
    for data_key in keyring["keys"]:
        assert_key_absent(backup, data_key)
    encrypted = encrypted_versions(backup)
    assert encrypted.keys() == versions.keys()
    for version, (stored_generation, ciphertext) in encrypted.items():
        assert stored_generation == generation
        if not any(opens_secret(key, ciphertext, versions[version]) for key in keyring["keys"]):
            pytest.fail("The exported keyring did not unlock a secret version.", pytrace=False)
    return set(keyring["keys"])


@pytest.mark.known_bug(
    reason="Python has no recovery key setup or staged backup validation.",
    issue=ISSUE_RECOVERY,
    raises=RecoveryAPIUnavailable,
)
def test_backup_alone_cannot_recover_secrets(target, request):
    _, source, recovery_key = request.getfixturevalue("recovery_source")
    admin_password = request.getfixturevalue("admin_password")
    unrelated_key = Fernet.generate_key()
    wrong_key = {"recovery_key": unrelated_key.decode("ascii")}
    key = {"recovery_key": recovery_key}
    markers = save_markers(source)
    site = source.post("/api/sites", json={"name": "Backup site"})
    assert site.status_code == 200
    device = source.post("/api/devices", json={
        "site_id": site.json()["id"], "ip": "192.0.2.1", "role": "ap",
        "model": "TNA-303X", "vendor": "tachyon", "username": "admin",
        "password": next(iter(markers.values())),
    })
    assert device.status_code == 200
    assert source.put("/api/settings", json={"temperature_unit": "c"}).status_code == 200
    first_id, first_backup = download_backup(source)
    assert_redacted(first_backup, markers)
    assert_key_absent(first_backup, recovery_key)
    with backup_database(first_backup) as db:
        (wrapped_keyring,) = db.execute("SELECT wrapped_keyring FROM recovery_keyring").fetchone()
    with pytest.raises(InvalidToken):
        Fernet(unrelated_key).decrypt(wrapped_keyring)
    check_validation(source, first_id, key, 1, markers)

    rotate(source)
    _, rotated = download_backup(source)
    restore_workspace = target.work_dir / "validate"
    restore_workspace.mkdir()
    restore_target = replace(target, work_dir=restore_workspace)

    with restore_target.start() as manager, manager.client() as client:
        complete_setup(client, admin_password)
        login(client, "admin", admin_password)
        assert client.put("/api/settings", json={"temperature_unit": "f"}).status_code == 200
        saved = client.post("/api/standards", json={
            "scope": {"level": "global", "id": "all"}, "fields": {"ntp": "192.0.2.99"},
        })
        assert saved.status_code == 201

        backup_id = upload_backup(client, first_backup)
        assert client.get(f"/api/backups/{backup_id}/download").status_code == 404
        assert client.post("/api/recovery/restore", json={"backup_id": backup_id, **key}).status_code == 404
        for fields, message in (({}, MISSING_KEY), (wrong_key, WRONG_KEY)):
            reject_restore(client, backup_id, fields, message, markers)
            assert_live_state(client, manager)
        check_validation(client, backup_id, key, 1, markers)

        older = version_four_backup(restore_workspace, first_backup)
        check_validation(client, upload_backup(client, older), key, 1, markers)

        for statement in (
            "CREATE TABLE bundled_keys (key TEXT)",
            "UPDATE devices SET site_id = 987654",
            "UPDATE secret_versions SET ciphertext = 'invalid'",
            "DROP TABLE standard_assignments",
            "DROP VIEW inventory_device_state",
            "DELETE FROM _sqlx_migrations WHERE version = 7",
            "UPDATE users SET password_hash = 'invalid' WHERE role = 'admin'",
            "UPDATE users SET password_hash = replace(password_hash, 'argon2id', 'unsupported') "
            "WHERE role = 'admin'",
            "UPDATE users SET username = 'invalid name' WHERE role = 'admin'",
            "UPDATE users SET enabled = 0 WHERE role = 'admin'",
        ):
            altered = alter_backup(restore_workspace, rotated, (statement,))
            bad_id = upload_backup(client, altered)
            reject_restore(client, bad_id, key, WRONG_KEY, markers)
            assert_live_state(client, manager)

        staged_id = upload_backup(client, rotated)
        check_validation(client, staged_id, key, 2, markers)
        assert_live_state(client, manager)

    with restore_target.start() as manager, manager.client() as client:
        login(client, "admin", admin_password)
        response = client.post(
            "/api/recovery/restore/validate", json={"backup_id": staged_id, **key}
        )
        assert response.status_code == 404
        assert_live_state(client, manager)


def check_validation(client, backup_id, key, generation, markers):
    response = client.post("/api/recovery/restore/validate", json={"backup_id": backup_id, **key})
    if response.status_code != 200:
        pytest.fail(f"Expected 200 from backup validation, got {response.status_code}.", pytrace=False)
    assert_redacted(response.content, markers)
    assert_key_absent(response.content, key["recovery_key"])
    assert response.json() == {
        "status": "validated", "backup_id": backup_id, "generation": generation,
    }


def assert_live_state(client, manager):
    assert client.get("/api/users/me").json() == {"username": "admin", "role": "admin"}
    assert client.get("/api/settings").json()["settings"]["temperature_unit"] == "f"
    assert client.get("/api/aps").json() == {"aps": []}
    assert client.get("/api/recovery/status").json() == {"status": "unconfigured"}
    standards = client.get("/api/standards", params={"scope": "global:all"})
    assert standards.json()["fields"] == {"ntp": "192.0.2.99"}
    with closing(sqlite3.connect(manager.db_path)) as db:
        assert db.execute("SELECT count(*) FROM secret_versions").fetchone() == (0,)


def upload_backup(client, backup):
    response = client.post(
        "/api/backups", files={"backup": ("backup.db", backup, "application/vnd.sqlite3")}
    )
    assert response.status_code == 201
    return response.json()["backup_id"]


def version_four_backup(workspace, backup):
    tables = (
        "_sqlx_migrations", "settings", "users", "sessions", "audit_events",
        "queue_jobs", "queue_site_leases", "recovery_keyring", "secret_versions",
        "backup_exports",
    )
    placeholders = ", ".join("?" for _ in tables)
    with backup_database(backup) as db:
        drops = db.execute(
            f"""
            SELECT printf('DROP %s "%w"', type, name)
            FROM sqlite_schema
            WHERE type IN ('view', 'table')
              AND name NOT GLOB 'sqlite_*'
              AND name NOT IN ({placeholders})
            ORDER BY type DESC
            """,
            tables,
        ).fetchall()
    return alter_backup(workspace, backup, (
        *(statement for (statement,) in drops),
        "DELETE FROM _sqlx_migrations WHERE version > 4",
    ))


def alter_backup(workspace, backup, statements):
    with TemporaryDirectory(dir=workspace) as directory:
        path = Path(directory, "fault.db")
        path.write_bytes(backup)
        with closing(sqlite3.connect(path)) as db, db:
            for statement in statements:
                db.execute(statement)
            db.commit()
            db.execute("VACUUM")
        return path.read_bytes()


@pytest.mark.known_bug(
    reason="Python has no recovery key setup or multipart backup upload.",
    issue=ISSUE_RECOVERY,
    raises=RecoveryAPIUnavailable,
)
def test_restore_upload_limits(recovery_source):
    _, client, _ = recovery_source
    unsupported = client.post(
        "/api/backups", headers={"Content-Type": "application/octet-stream"}, content=b"backup"
    )
    assert unsupported.status_code == 415

    def oversized_backup():
        yield (
            b'--backup-boundary\r\nContent-Disposition: form-data; '
            b'name="backup"; filename="large.db"\r\n\r\n'
        )
        block = b"0" * (1024 * 1024)
        for _ in range(64):
            yield block
        yield b"\r\n--backup-boundary--\r\n"

    oversized = client.post(
        "/api/backups",
        headers={"Content-Type": "multipart/form-data; boundary=backup-boundary"},
        content=oversized_backup(),
    )
    assert oversized.status_code == 413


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
    _, client, _ = recovery_source
    markers = save_markers(client)
    _, backup = download_backup(client)
    assert_redacted(backup, markers)
    assert {secret_id for secret_id, _ in encrypted_versions(backup)} == set(markers)

    for secret_id in markers:
        metadata = client.get(f"/api/secrets/{secret_id}")
        assert metadata.status_code == 200
        assert_redacted(metadata.content, markers)
        responses = [
            client.get(f"/api/snapshots/{secret_id}"),
            client.get(f"/api/diffs/{secret_id}"),
            client.post("/api/config-jobs/preview", json={"secret_id": secret_id}),
        ]
        for response in responses:
            assert response.status_code < 500
            assert_redacted(response.content, markers)

    logs = client.get("/api/logs")
    assert logs.status_code < 500
    assert_redacted(logs.content, markers)
