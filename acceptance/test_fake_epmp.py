"""Contract checks for the unverified ePMP fake."""

import httpx
import pytest

from acceptance.fakes.epmp import FakeEPMP
from acceptance.fakes.server import serve_fake_devices


@pytest.mark.parametrize("path", ["/cgi-bin/upgrade.cgi", "/cgi-bin/firmware_upload.cgi"])
def test_epmp_login_export_params_and_upload(path):
    device = FakeEPMP("127.0.0.1")
    with serve_fake_devices({device.ip: device.handler()}):
        with httpx.Client(verify=False, base_url=f"https://{device.ip}") as client:
            login = client.post("/admin/login")
            assert login.status_code == 200
            assert client.cookies["sysauth"] == "fake-auth"
            assert client.cookies["stok"] == "fake-stok"
            exported = client.get("/admin/config_export")
            assert exported.json() == {"config": {"device": {"name": "fake-epmp"}}}
            params = client.get("/admin/param?foo=bar&mode=active")
            assert params.json() == {"foo": "bar", "mode": "active"}
            uploaded = client.post(path, content=b"firmware")
            assert uploaded.json() == {"success": True}


def test_epmp_reports_running_and_inactive_bank():
    device = FakeEPMP("127.0.0.1", firmware="4.9.1", version="4.9.1", active_bank=2)
    with serve_fake_devices({device.ip: device.handler()}):
        response = httpx.get(f"https://{device.ip}/admin/status", verify=False)
    assert response.json() == {
        "version": "4.9.1", "firmware": "4.9.1", "active_bank": 2, "inactive_bank": 1,
    }
    assert device.verified is False
