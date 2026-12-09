"""Check artifact approval and eligibility over the public API."""

from hashlib import sha256
from http.client import HTTPConnection
from urllib.parse import urlsplit

import pytest

from acceptance.auth import login
from acceptance.fakes import serve_fake_devices
from acceptance.fakes.tachyon_firmware import firmware_handler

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


def oversized_request(client, manager):
    request = client.build_request("POST", UPLOAD)
    url = urlsplit(manager.url)
    connection = HTTPConnection(url.hostname, url.port, timeout=3)
    try:
        connection.putrequest("POST", UPLOAD)
        connection.putheader("Origin", manager.url)
        connection.putheader("Cookie", request.headers["cookie"])
        connection.putheader("Content-Type", "multipart/form-data; boundary=firmware")
        connection.putheader("Content-Length", str(501 * 1024 * 1024))
        connection.endheaders()
        with connection.getresponse() as response:
            return response.status
    finally:
        connection.close()


def assert_eligibility(client, facts, expected):
    response = client.get(ELIGIBILITY, params=facts)
    assert response.status_code == 200
    assert response.json() == {"eligible": expected}


def register_fake(client, loopback):
    recovery = client.post("/api/recovery/setup", json={}).raise_for_status().json()
    verified = client.post("/api/recovery/verify", json={"recovery_key": recovery["recovery_key"]})
    assert verified.status_code == 200
    site = client.post("/api/sites", json={"name": "Firmware test site"}).raise_for_status().json()
    assert client.post("/api/devices", json={
        "site_id": site["id"], "ip": loopback, "vendor": "tachyon", "model": "TNA-301",
        "role": "ap", "username": "test-radio", "password": "test-radio-password",
    }).status_code == 200
    return recovery["recovery_key"]


def restore(client, recovery_key, backup_id):
    body = {"backup_id": backup_id, "recovery_key": recovery_key}
    assert client.post("/api/recovery/restore/validate", json=body).status_code == 200
    assert client.post("/api/recovery/restore", json=body).status_code == 200


@pytest.mark.known_bug(
    reason="Python accepts firmware uploads without verifying the supplied checksum.",
    issue="https://github.com/sixtyops/manager/issues/1161",
    raises=UnverifiedUpload,
)
def test_tachyon_single_bank_requires_approved_image_and_running_version(
    manager, admin_client, admin_password,
):
    client = admin_client
    history = []
    loopback = "127.0.0.1"
    with serve_fake_devices({loopback: firmware_handler(loopback, history, version=RUNNING)}):
        content = b"offline test image"
        digest = sha256(content).hexdigest()
        wrong_checksum = upload(client, IMAGE, content, "0" * 64)
        if wrong_checksum.status_code == 200:
            raise UnverifiedUpload("The server accepted a mismatched SHA-256.")
        assert wrong_checksum.status_code == 400
        assert oversized_request(client, manager) == 413
        assert upload(client, IMAGE, b"").status_code == 400
        recovery_key = register_fake(client, loopback)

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
        assert_eligibility(client, facts, True)
    assert history == []
