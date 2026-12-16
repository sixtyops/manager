"""Check artifact approval and eligibility over the public API."""

from hashlib import sha256
from datetime import datetime, timezone
import sqlite3
from threading import Event
import time

import pytest

from acceptance.auth import login
from acceptance.fakes import serve_fake_devices
from acceptance.fakes.server import _tls_context
from acceptance.fakes.tachyon_firmware import firmware_handler
from acceptance.safety.arming import arm_firmware_attempt

IMAGE = "tna-30x-1.15.1-r55177.bin"
RUNNING = "1.12.3.55002"
UPLOAD = "/api/upload-firmware"
APPROVE = "/api/firmware/approve"
ELIGIBILITY = "/api/firmware/eligibility"


class UnverifiedUpload(AssertionError):
    pass


def upload(client, name, content, digest=None):
    return client.post(UPLOAD, files={
        "file": (name, content),
        "sha256": (None, digest or sha256(content).hexdigest()),
    })


def firmware_body(data, digest, *, preamble=b"", checksum_header=b""):
    yield preamble + (
        f'--firmware\r\nContent-Disposition: form-data; name="file"; filename="{IMAGE}"\r\n\r\n'
    ).encode()
    yield from data
    yield (
        b'\r\n--firmware\r\nContent-Disposition: form-data; name="sha256"\r\n'
        + checksum_header + b"\r\n" + digest.encode() + b"\r\n--firmware--\r\n"
    )


def stream_upload(client, data, digest, **framing):
    return client.post(UPLOAD, content=firmware_body(data, digest, **framing), headers={
        "Content-Type": "multipart/form-data; boundary=firmware",
    }, timeout=35)


def assert_eligibility(client, facts, expected):
    response = client.get(ELIGIBILITY, params=facts)
    assert response.status_code == 200
    assert response.json() == {"eligible": expected}


def register_fake(client, loopback, target_name, fingerprint=None, recovery_key=None):

    if recovery_key is None:
        recovery = client.post("/api/recovery/setup", json={}).raise_for_status().json()
        recovery_key = recovery["recovery_key"]
        verified = client.post("/api/recovery/verify", json={"recovery_key": recovery_key})
        assert verified.status_code == 200
    site = client.post("/api/sites", json={"name": "Firmware test site"}).raise_for_status().json()
    device = client.post("/api/devices", json={
        "site_id": site["id"], "ip": loopback, "vendor": "tachyon", "model": "TNA-301",
        "role": "ap", "username": "test-radio", "password": "test-radio-password",
    }).raise_for_status().json()
    pin_path = f"/api/devices/{device['id']}/pin-approval"
    deadline = time.monotonic() + 10
    while True:
        approved = client.post(pin_path, json={"fingerprint": fingerprint})
        if approved.status_code == 204:
            break
        assert approved.status_code == 409
        assert time.monotonic() < deadline, approved.text
        time.sleep(0.1)
    deadline = time.monotonic() + 30
    while True:
        aps = client.get("/api/aps").raise_for_status().json()["aps"]
        if any(row["ip"] == loopback and row.get("last_seen") for row in aps):
            break
        assert time.monotonic() < deadline, aps
        time.sleep(0.1)
    return device["id"], recovery_key
    return recovery["recovery_key"]


def restore(client, recovery_key, backup_id):
    body = {"backup_id": backup_id, "recovery_key": recovery_key}
    assert client.post("/api/recovery/restore/validate", json=body).status_code == 200
    assert client.post("/api/recovery/restore", json=body).status_code == 200


def approve_existing_pin(client, device_id, fingerprint):
    pin_path = f"/api/devices/{device_id}/pin-approval"
    deadline = time.monotonic() + 10
    while True:
        approved = client.post(pin_path, json={"fingerprint": fingerprint})
        if approved.status_code == 204:
            return
        assert approved.status_code == 409
        assert time.monotonic() < deadline, approved.text
        time.sleep(0.1)


@pytest.mark.known_bug(
    reason="Python accepts firmware uploads without verifying the supplied checksum.",
    issue="https://github.com/sixtyops/manager/issues/1161",
    raises=UnverifiedUpload,
)
def test_tachyon_single_bank_requires_approved_image_and_running_version(
    target, manager, admin_client, admin_password,
):
    client = admin_client
    writes = []
    requests = []
    system_reads = []
    fail_config_read = [False]
    loopback = "127.0.0.1"
    fake = firmware_handler(
        loopback, requests, version=RUNNING, write_attempts=writes, strict_update=True,
        fail_config_read=fail_config_read, reboot_delay_reads=2, system_reads=system_reads,
    )
    with serve_fake_devices({loopback: fake}) as fingerprint:
        registration = register_fake(client, loopback, target.name, fingerprint)
        device_id, recovery_key = registration if target.name == "rust" else (None, None)
        content = b"offline test image"
        digest = sha256(content).hexdigest()
        wrong_checksum = upload(client, IMAGE, content, "0" * 64)
        assert writes == []
        if wrong_checksum.status_code == 200:
            raise UnverifiedUpload("The server accepted a mismatched SHA-256.")
        assert wrong_checksum.status_code == 400
        mib = b"x" * (1024 * 1024)
        assert stream_upload(client, (mib,) * 500 + (b"x",), digest).status_code == 413
        assert stream_upload(client, (content,), digest, preamble=b"x" * 8192 + b"\r\n").status_code == 400
        header = b"X-Filler: " + b"x" * 8192 + b"\r\n"
        assert stream_upload(client, (content,), digest, checksum_header=header).status_code == 400
        assert upload(client, IMAGE, b"").status_code == 400
        assert writes == []

        facts = {
            "sha256": digest, "vendor": "tachyon", "model": "TNA-301",
            "running_version": RUNNING, "target_version": "1.15.1.55177",
        }
        assert client.post(APPROVE, json=facts).status_code == 404
        uploaded = upload(client, IMAGE, content)
        assert uploaded.status_code == 200
        assert uploaded.json() == {"sha256": digest, "filename": IMAGE, "size": len(content)}
        assert upload(client, IMAGE, content).json() == uploaded.json()
        assert_eligibility(client, facts, False)

        assert client.post("/api/users", json={
            "username": "operator", "password": admin_password, "role": "operator",
        }).status_code == 200
        with manager.client() as operator:
            login(operator, "operator", admin_password)
            assert upload(operator, IMAGE, content).status_code == 200
            assert operator.post(APPROVE, json=facts).status_code == 403

        incompatible = upload(client, "tna-303l-1.15.1-r55177.bin", b"other family")
        assert incompatible.status_code == 200
        for overrides in (
            {"sha256": incompatible.json()["sha256"]},
            {"model": "TNA-399"},
            {"vendor": "cambium"},
            {"running_version": ""},
            {"target_version": "1.15.1.5517"},
        ):
            changed = facts | overrides
            assert client.post(APPROVE, json=changed).status_code == 400
            assert_eligibility(client, changed, False)

        before = client.post("/api/backups", json={}).raise_for_status().json()["backup_id"]
        assert client.post(APPROVE, json=facts).json() == {"approved": True}
        assert client.post(APPROVE, json=facts).json() == {"approved": True}
        audit = client.get("/api/audit", params={"action": "firmware.approve"}).raise_for_status().json()
        assert audit["total"] == 1
        assert audit["items"][0]["actor"] == "admin"
        assert_eligibility(client, facts, True)
        assert_eligibility(client, facts | {"model": "TNA-303X"}, False)
        assert_eligibility(client, facts | {"running_version": "1.12.3.55001"}, False)
        after = client.post("/api/backups", json={}).raise_for_status().json()["backup_id"]

        restore(client, recovery_key, before)
        login(client, "admin", admin_password)
        assert_eligibility(client, facts, False)
        restore(client, recovery_key, after)
        login(client, "admin", admin_password)
        assert_eligibility(client, facts, False)
        approve_existing_pin(client, device_id, fingerprint)
        deadline = time.monotonic() + 30
        while True:
            aps = client.get("/api/aps").raise_for_status().json()["aps"]
            if any(row["ip"] == loopback and row.get("last_seen") for row in aps):
                break
            assert time.monotonic() < deadline, aps
            time.sleep(0.1)
        assert client.post(APPROVE, json=facts).json() == {"approved": True}
        assert_eligibility(client, facts, True)
        audit = client.get("/api/audit", params={"action": "firmware.approve"}).raise_for_status().json()
        assert audit["total"] == 2
        assert {item["actor"] for item in audit["items"]} == {"admin"}
        attempt_body = {"device_id": device_id, "sha256": digest}
        window_key = datetime.now(timezone.utc).date().isoformat()
        unarmed = client.post("/api/firmware/attempts", json=attempt_body, timeout=300)
        assert unarmed.status_code == 409
        assert writes == []
        with sqlite3.connect(manager.db_path) as database:
            assert database.execute("SELECT count(*) FROM firmware_attempts").fetchone()[0] == 0

        plan = f"firmware_attempt:v1:{device_id}:{digest}:TNA-301:{RUNNING}:1.15.1.55177"
        plan_digest = sha256(plan.encode()).hexdigest()
        arm_firmware_attempt(client, plan_digest, window_key)
        fail_config_read[0] = True
        failed_snapshot = client.post("/api/firmware/attempts", json=attempt_body, timeout=300)
        assert failed_snapshot.status_code == 409
        assert failed_snapshot.json() == {"detail": "Pre-update config snapshot failed."}
        assert writes == []
        with sqlite3.connect(manager.db_path) as database:
            assert database.execute(
                "SELECT consumed_at FROM armed_grants WHERE plan_digest=?", (plan_digest,),
            ).fetchone()[0] is None
        fail_config_read[0] = False

        response = client.post("/api/firmware/attempts", json=attempt_body, timeout=300)
        assert response.status_code == 200, f"{response.status_code}: {response.text} {response.headers}"
        attempt = response.json()
        assert attempt["state"] == "succeeded"
        assert attempt["outcome"] == "verified"
        assert attempt["starting_version"] == RUNNING
        assert attempt["target_version"] == "1.15.1.55177"
        assert client.get(f"/api/firmware/attempts/{attempt['id']}").json() == attempt
        assert [(method, path) for _ip, method, path in writes] == [
            ("PUT", "/cgi.lua/update"),
            ("POST", "/cgi.lua/update"),
        ]
        assert any(request[1:3] == ("GET", "/cgi.lua/status?type=system") for request in requests)
        assert any(request[1:3] == ("PUT", "/cgi.lua/update") and request[3] == IMAGE for request in requests)
        config_read = next(index for index, item in enumerate(requests)
                           if item[1:3] == ("GET", "/cgi.lua/config"))
        firmware_write = next(index for index, item in enumerate(requests)
                              if item[1:3] == ("PUT", "/cgi.lua/update"))
        assert config_read < firmware_write
        update = next(i for i, row in enumerate(requests)
                      if row[1:3] == ("POST", "/cgi.lua/update"))
        post_update_reads = [(version, uptime) for index, version, uptime in system_reads
                             if index > update]
        assert post_update_reads[:4] == [
            (RUNNING, 2**30), (RUNNING, 2**30),
            ("1.15.1.55177", 2**29), ("1.15.1.55177", 2**29),
        ]
        with sqlite3.connect(manager.db_path) as database:
            assert database.execute(
                "SELECT count(*) FROM config_snapshots WHERE device_id=? AND ciphertext!=''",
                (device_id,),
            ).fetchone()[0] >= 1
        writes_before_replay = len(writes)
        replay = client.post("/api/firmware/attempts", json=attempt_body, timeout=300)
        assert replay.status_code == 409
        assert len(writes) == writes_before_replay
        writes_before_stop = len(writes)
        assert client.post("/api/config/stop", json={"stopped": True, "reason": "acceptance"}).status_code == 200
        refused = client.post("/api/firmware/attempts", json={"device_id": device_id, "sha256": digest}, timeout=300)
        assert refused.status_code == 409
        assert len(writes) == writes_before_stop


@pytest.mark.parametrize("result", ["verified", "wrong-serial", "wrong-version"])
def test_tachyon_rotates_pin_only_after_verified_firmware(target, manager, admin_client, result):
    client = admin_client
    ip = "127.0.0.1"
    target_version = "1.15.1.55177"
    rotated = Event()
    new_context, new_pin = _tls_context()
    fake = firmware_handler(
        ip, [], version=RUNNING, strict_update=True, on_reboot=rotated.set,
        rebooted_serial="other-radio" if result == "wrong-serial" else None,
        installed_version=RUNNING if result == "wrong-version" else None,
    )
    with serve_fake_devices({ip: fake}, tls_rotation=(new_context, rotated)) as old_pin:
        device_id, _ = register_fake(client, ip, target.name, old_pin)
        content = b"firmware with a replacement certificate"
        digest = sha256(content).hexdigest()
        assert upload(client, IMAGE, content).status_code == 200
        client.post(APPROVE, json={
            "sha256": digest, "vendor": "tachyon", "model": "TNA-301",
            "running_version": RUNNING, "target_version": target_version,
        }).raise_for_status()
        window = datetime.now(timezone.utc).date().isoformat()
        plan = f"firmware_attempt:v1:{device_id}:{digest}:TNA-301:{RUNNING}:{target_version}"
        arm_firmware_attempt(client, sha256(plan.encode()).hexdigest(), window)
        with sqlite3.connect(manager.db_path) as database:
            database.execute("UPDATE devices SET next_poll_at=unixepoch()+300 WHERE id=?", (device_id,))
        attempt = client.post("/api/firmware/attempts", json={"device_id": device_id, "sha256": digest},
                              timeout=45).raise_for_status().json()
        assert rotated.is_set()
        with sqlite3.connect(manager.db_path) as database:
            pin, = database.execute(
                "SELECT lower(hex(pinned_fingerprint)) FROM devices WHERE id=?", (device_id,),
            ).fetchone()
            rotations = database.execute(
                "SELECT json_extract(detail_json,'$.old_fingerprint'), "
                "json_extract(detail_json,'$.new_fingerprint') FROM audit_events "
                "WHERE action='device.tls_pin.rotated_during_firmware' AND target=?",
                (str(device_id),),
            ).fetchall()
        if result != "verified":
            assert attempt["state"] == "held"
            assert attempt["outcome"] == {
                "wrong-serial": "reconnect_failed", "wrong-version": "version_mismatch",
            }[result]
            assert pin == old_pin
            assert rotations == []
            return
        assert (attempt["state"], attempt["outcome"]) == ("succeeded", "verified")
        assert pin == new_pin
        assert rotations == [(old_pin, new_pin)]
        deadline = time.monotonic() + 15
        while True:
            with sqlite3.connect(manager.db_path) as database:
                observation = database.execute(
                    "SELECT firmware_version, measured_status, last_error, pending_fingerprint "
                    "FROM devices WHERE id=?", (device_id,),
                ).fetchone()
            if observation == (target_version, "online", None, None):
                break
            assert time.monotonic() < deadline, observation
            time.sleep(0.1)
