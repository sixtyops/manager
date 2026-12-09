"""Check the unverified ePMP contract over loopback HTTPS."""

import json
from contextlib import contextmanager

import httpx
import pytest

from acceptance.fakes.epmp import FakeEPMP
from acceptance.fakes.server import serve_fake_devices


@contextmanager
def radio(**options):
    device = FakeEPMP("127.0.0.1", **options)
    assert device.verified is False
    with serve_fake_devices({device.ip: device.handler()}):
        with httpx.Client(base_url=f"https://{device.ip}", verify=False, trust_env=False) as client:
            yield client


def login(client):
    return client.post("/cgi-bin/luci", data={"username": "fixture", "password": "fixture"})


def session_root(response):
    return f"/cgi-bin/luci/;stok={response.json()['stok']}/admin"


def params(client, root, **form):
    return client.post(f"{root}/get_param", data={"act": "config_regular"} | form).json()


@pytest.mark.parametrize(("role", "sku", "mode", "ptp"), [
    ("SM", 53560, "2", "1"), ("AP", 53264, "1", "0"),
])
def test_identity_export_and_apply(role, sku, mode, ptp):
    with radio(role=role) as client:
        identity = client.get("/js/cambium_sku.js")
        assert identity.text.splitlines() == [f"window.sku = {sku};", "window.cambiumFWVersion = 'Version 5.11.0';"]
        root = session_root(login(client))
        export = client.post(f"{root}/config_export", data={"opts": "json"}).json()
        assert export["template_props"] == {"config_id": "0"}
        assert export["device_props"] == {
            "systemConfigDeviceName": "fake-epmp", "wirelessInterfaceMode": mode,
            "wirelessInterfacePTPMode": ptp, "wirelessInterfaceProtocolMode": "1",
        }
        changes = {"systemConfigDeviceName": "updated", "wirelessInterfaceSSID": "new-ssid"}
        form = {"changed_elements": json.dumps({"device_props": changes, "template_props": {"config_id": "0"}})}
        assert client.post(f"{root}/set_param", data=form).json()["success"] == 1
        assert params(client, root)["device_props"]["systemConfigDeviceName"] == "fake-epmp"
        poll = {"act": "status", "applyStatusNeeded": "true"}
        for finished in (0, 1):
            assert params(client, root, **poll)["template_props"]["applyFinished"] == finished
        readback = params(client, root)["device_props"]
        assert {key: readback[key] for key in changes} == changes


def test_logout_requires_matching_cookie_and_stok():
    with radio() as client:
        response = login(client)
        assert response.status_code == 200 and any(name.startswith("sysauth_") for name in response.cookies)
        root = session_root(response)
        assert client.post("/cgi-bin/luci/;stok=wrong/admin/logout").status_code == 401
        anonymous = client.build_request("POST", f"{root}/logout")
        del anonymous.headers["Cookie"]
        assert client.send(anonymous).status_code == 401
        assert client.post(f"{root}/logout").status_code == 200
        assert client.post(f"{root}/config_export").status_code == 401


def test_read_running_and_inactive_versions():
    with radio(running="5.11.0", inactive="5.10.4") as client:
        root = session_root(login(client))
        assert params(client, root)["device_props"]["cambiumCurrentuImageVersion"] == "5.11.0"
        assert params(client, root)["device_props"]["cambiumCurrentuImageIVersion"] == "5.10.4"
