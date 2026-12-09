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
    response = client.post("/api/recovery/restore", json={"backup_id": backup_id, **key_fields})
    assert response.status_code == 400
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
        old_key = setup.json()["recovery_key"]
        assert client.post("/api/recovery/verify", json={"recovery_key": old_key}).status_code == 200
        markers = save_markers(client)
        secret_id = next(iter(markers))
        replacement = "acceptance-rotation-replacement-marker"
        payload = {"name": secret_id, "value": replacement, "operation_id": 1}
        response = client.post("/api/secrets", json=payload)
        assert response.status_code == 201
        assert_redacted(response.content, {secret_id: replacement})
        assert response.json()["version"] == 2
        _, before = download_backup(client)
        assert_redacted(before, {secret_id: replacement})

        rejected = client.post("/api/recovery/rotate", json={"operation_id": 1, "new_key": "invalid"})
        assert rejected.status_code == 400
        with poll_health(manager):
            result = rotate(client)
        new_key = result["recovery_key"]
        assert result["generation"] == 2
        if new_key == old_key:
            pytest.fail("Rotation reused the recovery key.", pytrace=False)

    with target.start() as manager, manager.client() as client:
        login(client, "admin", admin_password)
        status = client.get("/api/recovery/status")
        assert status.status_code == 200
        operation_id = status.json()["rotation_operation_id"]
        assert operation_id == result["operation_id"]
        replay = rotate(client, operation_id)
        assert replay["generation"] == 2
        if replay["recovery_key"] != new_key:
            pytest.fail("Replay did not return the committed recovery key.", pytrace=False)
        repeated = client.post("/api/secrets", json=payload)
        assert repeated.status_code == 201
        assert repeated.json()["version"] == 2
        _, after = download_backup(client)

    assert_reencrypted(before, after, markers)
    assert_redacted(after, {secret_id: replacement})
    for key in (old_key, new_key):
        assert_key_absent(after, key)
    with backup_database(before) as db:
        (old_wrapped,) = db.execute("SELECT wrapped_keyring FROM recovery_keyring").fetchone()
    with backup_database(after) as db:
        (wrapped,) = db.execute("SELECT wrapped_keyring FROM recovery_keyring").fetchone()
        events = db.execute(
            "SELECT action, actor, COALESCE(target, '') FROM audit_events "
            "WHERE action IN ('recovery.rotation_completed', 'secret.rotation_staged') ORDER BY id"
        ).fetchall()
    assert events == [
        ("secret.rotation_staged", "admin", f"{secret_id}:2"),
        ("recovery.rotation_completed", "admin", "2"),
    ]
    with pytest.raises(InvalidToken):
        Fernet(old_key).decrypt(wrapped)
    previous = json.loads(Fernet(old_key).decrypt(old_wrapped))
    keyring = json.loads(Fernet(new_key).decrypt(wrapped))
    if set(previous["keys"]) & set(keyring["keys"]):
        pytest.fail("The current keyring still contains a retired data key.", pytrace=False)
    assert keyring["generation"] == result["generation"]
    for data_key in keyring["keys"]:
        assert_key_absent(after, data_key)
    for (name, version), (generation, ciphertext) in encrypted_versions(after).items():
        assert generation == keyring["generation"]
        marker = replacement if version == 2 else markers[name]
        if not any(opens_secret(key, ciphertext, marker) for key in keyring["keys"]):
            pytest.fail("The new recovery key did not unlock a secret version.", pytrace=False)


@pytest.mark.known_bug(
    reason="Python has no recovery key setup or staged restore of an encrypted database backup.",
    issue=ISSUE_RECOVERY,
    raises=RecoveryAPIUnavailable,
)
def test_backup_alone_cannot_recover_secrets(target, recovery_source, admin_password):
    _, source, recovery_key = recovery_source
    unrelated_key = Fernet.generate_key()
    markers = save_markers(source)
    use_markers(source, markers)
    assert source.put("/api/settings", json={"temperature_unit": "f"}).status_code == 200
    source_backup_id, backup = download_backup(source)
    assert_redacted(backup, markers)
    if recovery_key.encode() in backup or urlsafe_b64decode(recovery_key) in backup:
        pytest.fail("The database backup exposed its recovery key.", pytrace=False)
    with backup_database(backup) as db:
        (wrapped_keyring,) = db.execute("SELECT wrapped_keyring FROM recovery_keyring").fetchone()
    with pytest.raises(InvalidToken):
        Fernet(unrelated_key).decrypt(wrapped_keyring)

    old_store = markers | save_markers(source, start=len(markers), count=1)
    wrong_key = {"recovery_key": unrelated_key.decode("ascii")}
    reject_restore(source, source_backup_id, wrong_key, WRONG_KEY, old_store)
    use_markers(source, old_store)
    audit = source.get("/api/audit")
    assert audit.status_code == 200
    assert_redacted(audit.content, old_store)
    recovery_rows = [row for row in audit.json()["items"] if row["action"] == "recovery_restore"]
    assert recovery_rows
    assert all(row.get("result") and row.get("actor") for row in recovery_rows)

    restore_workspace = target.work_dir / "restore"
    restore_workspace.mkdir()
    restore_target = replace(target, work_dir=restore_workspace)
    with restore_target.start(fake_device_ips=(DEVICE_IP,)) as manager, manager.client() as client:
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
        use_markers(client, markers)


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
