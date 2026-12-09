"""Contract checks for the unverified Wave fake."""

import httpx

from acceptance.fakes.server import serve_fake_devices
from acceptance.fakes.wave import FakeWave


def test_wave_login_token_configuration_and_upgrade_lifecycle():
    device = FakeWave("127.0.0.1", firmware="2.3.4")
    with serve_fake_devices({device.ip: device.handler()}):
        with httpx.Client(verify=False, base_url=f"https://{device.ip}") as client:
            login = client.post("/api/auth/login", json={"username": "admin", "password": "fake"})
            assert login.status_code == 200
            token = login.json()["token"]
            assert token == device.token
            headers = {"x-auth-token": token}
            config = client.get("/api/configuration", headers=headers)
            assert config.json() == {"device": {"name": "fake-wave"}, "firmware": "2.3.4"}
            upgrade = client.post("/api/system/upgrade", headers=headers, content=b"image")
            assert upgrade.json() == {"accepted": True}
            assert device.rebooted is True
            status = client.get("/api/system/upgrade/status", headers=headers)
            assert status.json() == {"status": "complete"}
            stale = client.get("/api/configuration", headers=headers)
            assert stale.json()["firmware"] == "2.3.4"
    assert device.verified is False
