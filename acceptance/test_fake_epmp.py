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


@pytest.mark.parametrize(("role", "sku", "mode", "ptp", "fault"), [
    ("SM", 53560, "2", "1", None), ("AP", 53264, "1", "0", None),
    ("SM", 53560, "2", "1", "drop_after_apply"), ("SM", 53560, "2", "1", "incomplete_apply"),
])
def test_identity_export_and_apply(role, sku, mode, ptp, fault):
    with radio(role=role, fault=fault) as client:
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
        if fault == "drop_after_apply":
            with pytest.raises(httpx.RemoteProtocolError):
                client.post(f"{root}/set_param", data=form)
            root = session_root(login(client))
        else:
            assert client.post(f"{root}/set_param", data=form).json()["success"] == 1
            assert params(client, root)["device_props"]["systemConfigDeviceName"] == "fake-epmp"
            poll = {"act": "status", "applyStatusNeeded": "true"}
            for finished in (0, 1):
                assert params(client, root, **poll)["template_props"]["applyFinished"] == finished
        readback = params(client, root)["device_props"]
        assert readback["systemConfigDeviceName"] == "updated"
        assert readback.get("wirelessInterfaceSSID") == (None if fault == "incomplete_apply" else "new-ssid")


@pytest.mark.parametrize("fault", ["empty_export", "malformed_export"])
def test_bad_exports(fault):
    with radio(fault=fault) as client:
        response = client.post(f"{session_root(login(client))}/config_export", data={"opts": "json"})
        assert response.status_code == 200
        with pytest.raises(ValueError):
            response.json()


def test_slow_reply_and_tls_failure():
    with radio(reply_delay=0.2) as client:
        with pytest.raises(httpx.ReadTimeout):
            client.post("/cgi-bin/luci", timeout=0.05)
        with pytest.raises(httpx.ConnectError, match="CERTIFICATE_VERIFY_FAILED"):
            httpx.get(client.base_url.join("/js/cambium_sku.js"), trust_env=False)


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


@pytest.mark.parametrize("fault", ["html_login", "max_users", None])
def test_auth_faults(fault):
    now = 100
    with radio(fault=fault, clock=lambda: now) as client:
        response = login(client)
        if fault == "html_login":
            assert response.status_code == 200 and response.headers["Content-Type"] == "text/html"
            assert not response.cookies and "stok" not in response.text
        elif fault == "max_users":
            error = {"success": 0, "msg": "max_user_number_reached"}
            assert response.json() == error
            now += 59
            assert login(client).json() == error
            now += 1
            assert login(client).json()["stok"]
        else:
            root = session_root(response)
            now += 900
            assert client.post(f"{root}/config_export").status_code == 401
            assert client.post(f"{session_root(login(client))}/config_export").status_code == 200


@pytest.mark.parametrize(("running", "fault"), [
    ("5.10.4", None), ("5.11.0", None), ("5.11.0", "upload_failure"), ("5.11.0", "no_activation"),
])
def test_firmware_path_and_bank_readback(running, fault):
    with radio(running=running, inactive="5.9.0", fault=fault) as client:
        root = session_root(login(client))

        def read_bank(field):
            return params(client, root)["device_props"][f"cambiumCurrentuImage{field}Version"]

        assert (read_bank(""), read_bank("I")) == (running, "5.9.0")
        old = running == "5.10.4"
        legacy, explicit = "local_upload_image", "upload_sw_image_local"
        image = {"image": ("fixture.img", b"fake-ePMP-5.11.1")}
        assert client.post(f"{root}/{explicit if old else legacy}", files=image).status_code == 404
        upload = legacy if old else explicit
        if fault is None:
            incompatible = {"image": ("other.img", b"fake-other-model-5.11.1")}
            assert client.post(f"{root}/{upload}", files=incompatible).json()["success"] == 0
        reply = client.post(f"{root}/{upload}", files=image).json()
        status = "get_upload_status" if old else "get_upgrade_status"
        form = {} if old else {"type": "device", "debug": "true"}
        if not old:
            assert client.post(f"{root}/{status}", data=form).json()["status"] == 0
            assert client.post(f"{root}/upgrade_sw_image_local", data=form).json()["success"] == int(fault != "upload_failure")
        assert reply["success"] == int(fault != "upload_failure")
        ready = client.post(f"{root}/{status}", data=form).json()["status"] == 7
        assert ready == (fault != "upload_failure")
        assert (read_bank(""), read_bank("I")) == (running, "5.11.1" if ready else "5.9.0")
        assert client.post(f"{root}/reboot").json()["success"] == 1
        assert client.post(f"{root}/get_param", data={"act": "config_regular"}).status_code == 401
        root = session_root(login(client))
        if fault:
            assert (read_bank(""), read_bank("I")) == (running, "5.11.1" if ready else "5.9.0")
        else:
            assert (read_bank(""), read_bank("I")) == ("5.11.1", running)
            assert client.post(f"{root}/{legacy}", files=image).status_code == 404
