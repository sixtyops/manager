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
    assert response.status_code == 200
    stok = response.json()["stok"]
    assert stok
    assert any(name.startswith("sysauth_") for name in response.cookies)
    return f"/cgi-bin/luci/;stok={stok}/admin"


def successful_reply(response):
    assert response.status_code == 200
    payload = response.json()
    assert payload["success"] == 1
    return payload


def params(client, root, **form):
    return successful_reply(client.post(f"{root}/get_param", data={"act": "config_regular"} | form))


def banks(client, root):
    props = params(client, root)["device_props"]
    return props["cambiumCurrentuImageVersion"], props["cambiumCurrentuImageIVersion"]


@pytest.mark.parametrize(("role", "sku", "mode", "ptp", "fault"), [
    ("SM", 53560, "2", "1", None), ("AP", 53264, "1", "0", None),
    ("SM", 53560, "2", "1", "drop_after_apply"), ("SM", 53560, "2", "1", "incomplete_apply"),
])
def test_identity_export_and_apply(role, sku, mode, ptp, fault):
    with radio(role=role, fault=fault) as client:
        identity = client.get("/js/cambium_sku.js")
        assert identity.status_code == 200
        assert identity.text.splitlines() == [f"window.sku = {sku};", "window.cambiumFWVersion = 'Version 5.11.0';"]
        root = session_root(login(client))
        export = successful_reply(client.post(f"{root}/config_export", data={"opts": "json"}))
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
            successful_reply(client.post(f"{root}/set_param", data=form))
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
            client.post("/cgi-bin/luci", timeout=httpx.Timeout(5.0, read=0.05))
        with pytest.raises(httpx.ConnectError, match="CERTIFICATE_VERIFY_FAILED"):
            httpx.get(client.base_url.join("/js/cambium_sku.js"), trust_env=False)


def test_logout_requires_matching_cookie_and_stok():
    with radio() as client:
        root = session_root(login(client))
        assert client.post("/cgi-bin/luci/;stok=wrong/admin/logout").status_code == 401
        anonymous = client.build_request("POST", f"{root}/logout")
        del anonymous.headers["Cookie"]
        assert client.send(anonymous).status_code == 401
        successful_reply(client.post(f"{root}/logout"))
        assert client.post(f"{root}/config_export").status_code == 401


def test_read_running_and_inactive_versions():
    with radio(running="5.11.0", inactive="5.10.4") as client:
        root = session_root(login(client))
        assert banks(client, root) == ("5.11.0", "5.10.4")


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
            assert response.status_code == 200
            assert response.json() == error
            now += 59
            response = login(client)
            assert response.status_code == 200
            assert response.json() == error
            now += 1
            session_root(login(client))
        else:
            root = session_root(response)
            now += 900
            assert client.post(f"{root}/config_export").status_code == 401
            successful_reply(client.post(f"{session_root(login(client))}/config_export"))


@pytest.mark.parametrize(("running", "fault"), [
    ("5.10.4", None), ("5.11.0", None), ("5.11.0", "no_activation"),
])
def test_firmware_path_and_bank_readback(running, fault):
    with radio(running=running, inactive="5.9.0", fault=fault) as client:
        root = session_root(login(client))
        assert banks(client, root) == (running, "5.9.0")
        old = running == "5.10.4"
        legacy, explicit = "local_upload_image", "upload_sw_image_local"
        image = {"image": ("fixture.img", b"fake-ePMP-5.11.1")}
        assert client.post(f"{root}/{explicit if old else legacy}", files=image).status_code == 404
        upload = legacy if old else explicit
        incompatible = {"image": ("other.img", b"fake-other-model-5.11.1")}
        rejected = client.post(f"{root}/{upload}", files=incompatible)
        assert rejected.status_code == 200
        assert rejected.json()["success"] == 0
        successful_reply(client.post(f"{root}/{upload}", files=image))
        status = "get_upload_status" if old else "get_upgrade_status"
        form = {} if old else {"type": "device", "debug": "true"}
        if not old:
            assert successful_reply(client.post(f"{root}/{status}", data=form))["status"] == 0
            successful_reply(client.post(f"{root}/upgrade_sw_image_local", data=form))
        for _ in range(2):
            assert successful_reply(client.post(f"{root}/{status}", data=form))["status"] == 0
            assert banks(client, root) == (running, "5.9.0")
        assert successful_reply(client.post(f"{root}/{status}", data=form))["status"] == 7
        assert banks(client, root) == (running, "5.11.1")
        successful_reply(client.post(f"{root}/reboot"))
        assert client.post(f"{root}/get_param", data={"act": "config_regular"}).status_code == 401
        root = session_root(login(client))
        if fault == "no_activation":
            assert banks(client, root) == (running, "5.11.1")
        else:
            assert banks(client, root) == ("5.11.1", running)
            assert client.post(f"{root}/{legacy}", files=image).status_code == 404


def test_reboot_after_failed_upload_keeps_both_banks():
    initial = ("5.11.0", "5.9.0")
    with radio(running=initial[0], inactive=initial[1], fault="upload_failure") as client:
        root = session_root(login(client))
        assert banks(client, root) == initial
        image = {"image": ("fixture.img", b"fake-ePMP-5.11.1")}
        upload = client.post(f"{root}/upload_sw_image_local", files=image)
        assert upload.status_code == 200
        assert upload.json()["success"] == 0
        form = {"type": "device", "debug": "true"}
        trigger = client.post(f"{root}/upgrade_sw_image_local", data=form)
        assert trigger.status_code == 409
        assert trigger.json()["success"] == 0
        assert successful_reply(client.post(f"{root}/get_upgrade_status", data=form))["status"] == 0
        assert banks(client, root) == initial
        successful_reply(client.post(f"{root}/reboot"))
        assert client.post(f"{root}/get_param", data={"act": "config_regular"}).status_code == 401
        assert banks(client, session_root(login(client))) == initial
