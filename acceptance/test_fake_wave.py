"""Contract checks for the unverified Wave fake."""

from contextlib import contextmanager

import httpx
import pytest

from acceptance.fakes.server import serve_fake_devices
from acceptance.fakes.wave import FakeWave

IP = "127.0.0.1"
LOGIN = "/user/login"
CONFIG = "/system/airos/configuration"
UPGRADE = "/system/upgrade"
REBOOT = "/system/reboot"
CREDENTIALS = {"username": "admin", "password": "fake"}
UPDATED = {
    "system": {"hostname": "updated-wave"},
    "wireless": {"interfaces": [{"ssid": "updated", "apMode": True, "ptpMode": True}]},
}


@contextmanager
def wave_client(*, verify=False, **options):
    with serve_fake_devices({IP: FakeWave(IP, **options).handler()}):
        with httpx.Client(
            base_url=f"https://{IP}/api/v1.0", verify=verify, trust_env=False, timeout=2
        ) as client:
            yield client


def login(client):
    response = client.post(LOGIN, json=CREDENTIALS)
    assert response.status_code == 200
    assert "token" not in response.json()
    return {"x-auth-token": response.headers["x-auth-token"]}


def test_wave_identity_and_configuration():
    with wave_client() as client:
        assert client.get("/public/device").raise_for_status().json() == {
            "identification": {"family": "wave", "model": "Wave-Nano"},
        }
        assert client.get(CONFIG).status_code == 401
        assert client.put(CONFIG, json=UPDATED).status_code == 401
        for bad_login in ({"data": CREDENTIALS}, {"json": {"username": "admin"}}):
            failure = client.post(LOGIN, **bad_login)
            assert failure.status_code == 200
            assert failure.headers["content-type"] == "text/html"
            assert "x-auth-token" not in failure.headers
        headers = login(client)
        before = client.get(CONFIG, headers=headers).raise_for_status().json()
        assert before["wireless"]["interfaces"] == [{"apMode": False, "ptpMode": False}]
        applied = client.put(CONFIG, headers=headers, json=UPDATED)
        assert applied.raise_for_status().json() == {"error": 0, "statusCode": 200}
        assert client.get(CONFIG, headers=headers).raise_for_status().json() == UPDATED


def test_wave_rejects_expired_token():
    with wave_client(session_ttl=0) as client:
        assert client.get(CONFIG, headers=login(client)).status_code == 401


@pytest.mark.parametrize(("mode", "body"), [("empty", b""), ("malformed", b"{")])
def test_wave_unreadable_configuration(mode, body):
    with wave_client(configuration_read=mode) as client:
        response = client.get(CONFIG, headers=login(client)).raise_for_status()
        assert response.content == body


@pytest.mark.parametrize("disconnect", [False, True])
def test_wave_apply_readback(disconnect):
    with wave_client(configuration_read="incomplete", disconnect_after_apply=disconnect) as client:
        headers = login(client)
        if disconnect:
            with pytest.raises(httpx.RemoteProtocolError):
                client.put(CONFIG, headers=headers, json=UPDATED)
            headers = login(client)
        else:
            response = client.put(CONFIG, headers=headers, json=UPDATED)
            assert response.raise_for_status().json()["error"] == 0
        first_read = client.get(CONFIG, headers=headers).raise_for_status().json()
        assert first_read == {"system": UPDATED["system"]}
        assert client.get(CONFIG, headers=headers).raise_for_status().json() == UPDATED


def test_wave_login_read_timeout():
    with wave_client(slow_login=True) as client:
        with pytest.raises(httpx.ReadTimeout):
            client.post(LOGIN, json=CREDENTIALS, timeout=httpx.Timeout(2, read=0.1))


def test_wave_tls_verification_failure():
    with wave_client(verify=True) as client:
        with pytest.raises(httpx.ConnectError, match="CERTIFICATE_VERIFY_FAILED"):
            client.get("/public/device")


@pytest.mark.parametrize("outcome", ["activated", "incompatible", "unconfirmed"])
def test_wave_firmware_lifecycle(outcome):
    with wave_client(unconfirmed_activation=outcome == "unconfirmed") as client:
        headers = login(client)

        def version():
            reply = client.get("/device", headers=headers).raise_for_status().json()
            return reply["identification"]["firmwareVersion"]

        assert version() == "2.3.4"
        assert client.post(f"{UPGRADE}/discard", headers=headers, content=b"").status_code == 200
        assert client.post(f"{UPGRADE}/direct", headers=headers, content=b"image").status_code == 400
        image = b"wrong-image" if outcome == "incompatible" else b"wave-image"
        upload = client.post(f"{UPGRADE}/direct", headers=headers,
                             files={"file": ("firmware.bin", image, "application/octet-stream")})
        assert upload.raise_for_status().json()["error"] == 0
        status = client.get(UPGRADE, headers=headers).raise_for_status().json()
        assert version() == "2.3.4"
        if outcome == "incompatible":
            assert status == {"status": "failed", "failureReason": "FIRMWARE_INCOMPATIBLE"}
            assert client.post(f"{UPGRADE}/discard", headers=headers, content=b"").status_code == 200
            assert client.get(UPGRADE, headers=headers).raise_for_status().json() == {"status": "idle"}
            return

        assert status == {"status": "finished", "progressPercent": 100, "metadata": {"version": "2.4.0"}}
        assert client.post(REBOOT, headers=headers, json={"timeout": 0}).raise_for_status().json()["error"] == 0
        assert client.get("/device", headers=headers).status_code == 401
        new_headers = login(client)
        assert new_headers != headers
        headers = new_headers
        assert version() == "2.3.4"
        expected = "2.4.0" if outcome == "activated" else "2.3.4"
        assert [version(), version()] == [expected, expected]
