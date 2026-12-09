"""Black-box config backup behavior through a Tachyon fake."""

import json
import time
from concurrent.futures import ThreadPoolExecutor, TimeoutError
from threading import Event

import pytest

from .auth import complete_setup, login

from .fakes import serve_fake_devices
from .fakes.tachyon_backup import BackupTachyon


def backup_handler(radio, role, hold_export):
    radio.config["system"] = {
        "name": f"backup-test-{role}",
        "users": [{"username": "admin", "password_hash": "fixture-hash"}],
    }
    radio.config["services"] = {"snmp": {"enabled": False}}
    base = radio.handler()
    wireless = ("/cgi.lua/status", "wireless,zones")
    identity = json.loads(base.replies[wireless])
    for vap in identity["wireless"]["vaps"]:
        vap["operationMode"] = "ap" if role == "ap" else "sta"
    system = ("/cgi.lua/status", "system")
    status = json.loads(base.replies[system])
    status["system"]["serial"] = f"backup-test-{role}"

    class Handler(base):
        replies = base.replies | {
            wireless: json.dumps(identity).encode(),
            system: json.dumps(status).encode(),
        }

        def do_GET(self):
            if self.path == "/cgi.lua/config":
                if self.headers.get("Cookie") != "token=fake-token":
                    self.send_error(401)
                    return
                hold_export()
            super().do_GET()

    return Handler


@pytest.fixture
def backup_radio(target):
    radio = BackupTachyon()
    cpe = BackupTachyon()
    cpe.ip = "::1"
    entered, release = Event(), Event()
    release.set()

    def hold_export():
        entered.set()
        release.wait(timeout=18)

    handlers = {radio.ip: backup_handler(radio, "ap", hold_export)}
    if target.name == "rust":
        handlers[cpe.ip] = backup_handler(cpe, "cpe", lambda: None)
    with serve_fake_devices(handlers, connection_timeout=20) as fingerprint:
        try:
            yield radio, cpe, fingerprint, entered, release
        finally:
            release.set()


def wait_for(result, *, seconds=10):
    deadline = time.monotonic() + seconds
    while time.monotonic() < deadline:
        if value := result():
            return value
        time.sleep(0.05)
    pytest.fail("Manager did not reach the expected state before the deadline.")


def setup_site(admin):
    recovery = admin.post("/api/recovery/setup", json={})
    assert recovery.status_code == 201
    assert admin.post("/api/recovery/verify", json={
        "recovery_key": recovery.json()["recovery_key"],
    }).status_code == 200
    site = admin.post("/api/sites", json={"name": "Backup test"})
    assert site.status_code == 200
    return site.json()["id"]


def register_and_verify(admin, operator, ip, fingerprint, site_id, parent=None):
    role = "ap" if parent is None else "cpe"
    added = admin.post("/api/devices", json={
        "ip": ip, "site_id": site_id, "vendor": "tachyon", "model": "TNA-301",
        "role": role, "parent_device_id": parent,
        "username": "admin", "password": "fake-password",
    })
    assert added.status_code == 200
    device_id = added.json()["id"]
    path = f"/api/configs/{ip}/poll"
    assert admin.post(path, headers={"Idempotency-Key": "unverified"}).status_code == 409
    assert admin.post(path).status_code == 400

    approval = f"/api/devices/{device_id}/pin-approval"
    assert operator.post(approval, json={"fingerprint": fingerprint}).status_code == 403

    def approve_pending_pin():
        response = admin.post(approval, json={"fingerprint": fingerprint})
        assert response.status_code in (204, 409)
        return response.status_code == 204

    wait_for(approve_pending_pin)
    audit = admin.get("/api/audit", params={"action": "device.pin_approved"}).json()
    assert audit["total"] == (1 if parent is None else 2)
    assert audit["items"][0]["actor"] == "admin"
    collection = f"{role}s"
    wait_for(lambda: any(
        device["id"] == device_id and device["status"] == "online"
        for device in admin.get(f"/api/{collection}").json()[collection]
    ))
    return device_id


def start_backup(client, ip, operation):
    started = client.post(f"/api/configs/{ip}/poll", headers={"Idempotency-Key": operation})
    assert started.status_code == 202
    path = started.json()["status_url"]
    assert started.headers["location"] == path == f"/api/configs/{ip}/poll/{operation}"
    return path


def finished_backup(client, path):
    def read_status():
        response = client.get(path)
        assert response.status_code in (200, 202)
        return response.json() if response.status_code == 200 else None

    return wait_for(read_status)


def assert_restore_waits_for_backup(manager, operator, radio, entered, release):
    entered.clear()
    release.clear()
    try:
        path = start_backup(operator, radio.ip, "stalled-export")
        assert entered.wait(timeout=2)
        assert operator.get(path).status_code == 202
        assert start_backup(operator, radio.ip, "stalled-export") == path
        with manager.client() as guest, ThreadPoolExecutor(max_workers=1) as pool:
            restore = pool.submit(guest.post, "/api/recovery/restore", json={}, timeout=25)
            with pytest.raises(TimeoutError):
                restore.result(timeout=0.2)
            assert restore.result(timeout=20.5).status_code == 401
        assert finished_backup(operator, path) == {"success": False, "code": "deadline"}
    finally:
        release.set()


def check_rust_backup(manager, admin, admin_password, radio, cpe, fingerprint, entered, release):
    with manager.client() as operator:
        assert admin.post("/api/users", json={
            "username": "operator", "password": admin_password, "role": "operator",
        }).status_code == 200
        login(operator, "operator", admin_password)
        site = setup_site(admin)
        ap_id = register_and_verify(admin, operator, radio.ip, fingerprint, site)
        register_and_verify(admin, operator, cpe.ip, fingerprint, site, parent=ap_id)

        path = start_backup(operator, radio.ip, "first")
        first = finished_backup(operator, path)
        assert first["success"] is True and first["changed"] is True
        assert admin.get(path).status_code == 404
        replay = operator.post(f"/api/configs/{radio.ip}/poll", headers={"Idempotency-Key": "first"})
        assert replay.status_code == 200
        assert replay.json() == first

        repeat = finished_backup(admin, start_backup(admin, radio.ip, "repeat"))
        assert repeat == dict(first, changed=False)
        base = f"/api/configs/{radio.ip}"
        assert [row["id"] for row in admin.get(base).json()["history"]] == [first["id"]]

        radio.config["system"]["name"] = "changed-backup-test"
        changed = finished_backup(operator, start_backup(operator, radio.ip, "changed"))
        assert changed["success"] is True and changed["changed"] is True
        assert changed["config_hash"] != first["config_hash"]
        assert_restore_waits_for_backup(manager, operator, radio, entered, release)
        assert [row["id"] for row in admin.get(base).json()["history"]] == [changed["id"], first["id"]]
        latest = admin.get(f"{base}/latest").json()
        assert latest["config_hash"] == changed["config_hash"]
        assert latest["config_json"]["system"]["users"][0]["password_hash"] == "[redacted]"
        cpe_result = finished_backup(operator, start_backup(operator, cpe.ip, "cpe"))
        assert cpe_result["success"] is True and cpe_result["changed"] is True
        cpe_latest = admin.get(f"/api/configs/{cpe.ip}/latest")
        assert cpe_latest.status_code == 200
        assert cpe_latest.json()["id"] == cpe_result["id"]
        assert admin.get(f"/api/configs/{cpe.ip}/snapshot/{first['id']}").status_code == 404

        audit = admin.get("/api/audit", params={"action": "backup.saved"}).json()
        assert audit["total"] == 4
        assert [item["actor"] for item in audit["items"]] == ["operator", "operator", "admin", "operator"]
        assert radio.writes == cpe.writes == []


def check_shutdown_during_backup(target, admin_password, radio, entered, release):
    try:
        with target.start(fake_device_ips=(radio.ip,)) as manager, manager.client() as admin:
            login(admin, "admin", admin_password)
            entered.clear()
            release.clear()
            path = start_backup(admin, radio.ip, "shutdown-export")
            assert entered.wait(timeout=2)
            assert admin.get(path).status_code == 202
            stopping = time.monotonic()
        assert time.monotonic() - stopping < 5
    finally:
        release.set()

    with target.start(fake_device_ips=(radio.ip,)) as manager, manager.client() as admin:
        login(admin, "admin", admin_password)
        status = admin.get(path)
        assert status.status_code in (202, 409)
        if status.status_code == 202:
            assert status.json() == {"status_url": path}
        else:
            assert status.json()["detail"] == "Retry the backup with the same idempotency key."


class DuplicateBackupVersion(AssertionError):
    pass


@pytest.mark.known_bug(
    reason="Python adds a history row when an unchanged config poll should add no version.",
    issue="https://github.com/sixtyops/manager/issues/1097",
    raises=DuplicateBackupVersion,
)
def test_tachyon_config_poll_creates_version_and_deduplicates(target, admin_password, backup_radio):
    device, cpe, fingerprint, entered, release = backup_radio
    if target.name == "rust":
        with target.start(fake_device_ips=(device.ip, cpe.ip)) as manager, manager.client() as admin:
            complete_setup(admin, admin_password)
            login(admin, "admin", admin_password)
            check_rust_backup(manager, admin, admin_password, device, cpe, fingerprint, entered, release)
        check_shutdown_during_backup(target, admin_password, device, entered, release)
        return

    with target.start(fake_device_ips=(device.ip,)) as manager, manager.client() as client:
        complete_setup(client, admin_password)
        login(client, "admin", admin_password)
        added = client.post("/api/aps", data={
            "ip": device.ip, "username": "admin", "password": "fake-password",
        })
        assert added.status_code == 200

        first = client.post(f"/api/configs/{device.ip}/poll")
        assert first.status_code == 200
        assert first.json()["success"] is True
        assert first.json()["changed"] is True
        first_history = client.get(f"/api/configs/{device.ip}")
        assert first_history.status_code == 200
        assert len(first_history.json()["history"]) == 1
        first_id = first_history.json()["history"][0]["id"]

        second = client.post(f"/api/configs/{device.ip}/poll")
        assert second.status_code == 200
        assert second.json()["success"] is True
        assert second.json()["config_hash"] == first.json()["config_hash"]
        second_history = client.get(f"/api/configs/{device.ip}")
        assert second_history.status_code == 200
        rows = second_history.json()["history"]
        if len(rows) == 2 and rows[0]["id"] != first_id and rows[1]["id"] == first_id:
            raise DuplicateBackupVersion("An unchanged repeat added a history row.")
        assert second.json()["changed"] is False
        assert [row["id"] for row in rows] == [first_id]

        latest = client.get(f"/api/configs/{device.ip}/latest")
        assert latest.status_code == 200
        assert latest.json()["config_hash"] == first.json()["config_hash"]
        assert latest.json()["ip"] == device.ip

        wrong_device = client.get(f"/api/configs/127.0.0.2/snapshot/{first_id}")
        assert wrong_device.status_code == 404
        assert wrong_device.json()["detail"] == "Config snapshot not found"

