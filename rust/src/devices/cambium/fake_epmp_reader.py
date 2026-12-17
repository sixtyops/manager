"""Extend the local T2 fake with identity fields and reader faults."""

import json
import ssl
import subprocess
import sys
import tempfile
import threading
from contextlib import suppress
from http.server import ThreadingHTTPServer
from pathlib import Path

from acceptance.fakes.epmp import FakeEPMP, LUCI, RUNNING


role, fault = sys.argv[1:]
SERIAL = "fixture-serial"
traffic = []
release_reply = threading.Event()
export_settings = json.loads(
    Path(__file__).with_name("native_export.json").read_text()
)["device_props"]
lockouts = {
    "locked": "Account is locked, 3 minutes left",
    "locked_joined": "ACCOUNT IS LOCKED, try 8 failed. 3minutes left",
    "locked_singular": "Account is locked, 7 minute left",
    "locked_zero": "Account is locked, 0 minutes left",
    "locked_no_timer": "Account is locked",
}
hw_models = {
    "msn_serial": "5 GHz ePMP 4616 (FCC)",
    "hw_model_ac": "5 GHz ePMP3000L (FCC)",
    "hw_model_legacy": "5 GHz ePMP 1000 GPS (FCC)",
}
password_changes = {
    "forced_msg": {"msg": "password_change_required"},
    "forced_error": {"error": "must change password"},
    "forced_message": {"message": "change your password"},
    "forced_nested": {"result": {"reason": "password must be changed"}},
    "forced_code": {"code": "password_expired"},
    "forced_text": {"action": "changePassword"},
    "forced_new_text": {"actions": ["newPasswordRequired"]},
    "forced_bool": {"changePassword": True},
    "forced_int": {"password_change_required": 1},
    "forced_string": {"newPasswordRequired": " TRUE "},
    "forced_digit": {"newPasswordRequired": "1"},
    "forced_forbidden": {"newPasswordRequired": "yes"},
}


class ReaderDevice(FakeEPMP):
    def login(self, form):
        traffic.append("login")
        if fault in lockouts:
            return {"success": 0, "msg": lockouts[fault]}, 200
        if fault == "forced_html":
            return b"<html>Must change password</html>", 200, "text/html"
        result = super().login(form)
        if len(result) != 4:
            return result
        payload, status, content_type, headers = result
        headers["Set-Cookie"] = headers["Set-Cookie"].replace("sysauth_fake", self.cookie_name)
        payload.update(password_changes.get(fault, {}))
        payload["userRole"] = "admin"
        if fault == "forced_forbidden":
            status = 403
        if fault == "false_password_flags":
            payload.update(changePassword=False, newPasswordRequired="false")
        if fault in {"redirect_login", "slow_login_body", "oversized_login_body"}:
            headers["Location"] = f"{LUCI}/;stok={payload['stok']}/admin/"
            body = b" " * (256 * 1024 + 1) if fault == "oversized_login_body" else b"{}"
            return body, 302, content_type, headers
        if fault == "offsite_redirect":
            headers["Location"] = "https://127.0.0.1:1/unexpected"
            return b"", 302, content_type, headers
        if fault == "offsite_redirect_path_token":
            headers["Location"] = f"https://127.0.0.1:1{LUCI}/;stok={payload['stok']}/admin/"
            return b"", 302, content_type, headers
        if fault == "offsite_redirect_body_token":
            headers["Location"] = "https://127.0.0.1:1/unexpected"
            return payload, 302, content_type, headers
        if fault == "missing_cookie":
            headers = None
        return payload, status, content_type, headers

    def params(self, endpoint, form):
        if endpoint == "get_param":
            peers = json.loads(Path(__file__).with_name("connected_sta.json").read_text())
            if form == {"act": "status", "debug": "true"}:
                if fault == "peers_missing" or role != "AP":
                    peers = {}
                if fault == "peers_invalid":
                    peers["cambiumAPConnectedSTATable"].append({})
                if fault in {"status_serial", "status_mac"}:
                    peers["cambiumWirelessMACAddress"] = "02:AA:00:00:00:01"
                if fault == "status_serial":
                    peers["cambiumESN"] = SERIAL
                return {"success": "1", "device_props": peers}, 200
            if form != {"act": "config_regular", "debug": "true"}:
                return {"success": 0}, 400
            payload, status = super().params(endpoint, form)
            props = payload["device_props"]
            if fault not in {"status_mac", "status_serial"}:
                props["cambiumWirelessMACAddress"] = (
                    "02:AA:00:00:00:10" if role == "AP" else "02:AA:00:00:00:01"
                )
            if fault == "moving_peer" and device.session >= 3:
                peers["cambiumAPConnectedSTATable"][0]["connectedSTAIP"] = "192.0.2.20"
            if role == "AP" and fault in {"", "moving_peer"}:
                props.update(peers)
            if fault == "msn_serial":
                props["cambiumEPMPMSN"] = SERIAL
            elif fault not in {"missing_serial", "status_serial"}:
                props["cambiumDeviceSerialNumber"] = SERIAL
            if fault in hw_models:
                props["cambiumHWModel"] = hw_models[fault]
            if fault == "firmware_mismatch":
                props[RUNNING] = "5.11.1"
            return payload, status
        if endpoint == "config_export":
            if form != {"opts": "json"}:
                return {"success": 0}, 400
            payload, status = super().params(endpoint, form)
            if isinstance(payload, dict):
                payload["device_props"] = export_settings | payload["device_props"]
                if fault == "partial_export":
                    del payload["template_props"]
                if fault == "missing_export_field":
                    del payload["device_props"]["systemConfigDeviceName"]
                if fault == "missing_export_settings":
                    del payload["device_props"]["mgmtVLANEnable"]
                if fault == "oversized_export":
                    return b" " * (1024 * 1024 + 1), status
                return b"\n" + json.dumps(payload, indent=2).encode() + b"\n", status
            return payload, status
        return {"success": 0}, 404


device = ReaderDevice(
    "127.0.0.1", role=role,
    fault=fault if fault in {"max_users", "malformed_export", "empty_export", "html_login"} else None,
)


class Handler(device.handler()):
    def end_headers(self):
        super().end_headers()
        if (
            (fault == "slow_login_body" and self.path == LUCI)
            or (fault == "slow_export" and self.path.endswith("/admin/config_export"))
        ):
            release_reply.wait(timeout=10)

    def reply(self, *args, **kwargs):
        with suppress(ConnectionError, ssl.SSLEOFError):
            super().reply(*args, **kwargs)

    def do_GET(self):
        traffic.append("sku")
        super().do_GET()

    def dispatch(self, form, image):
        if self.path == LUCI:
            return super().dispatch(form, image)
        endpoint = self.path.rpartition("/admin/")[2]
        cookie = self.headers.get("Cookie")
        session_cookie = f"{device.cookie_name}=session-{device.session}"
        if endpoint == "logout" and cookie and cookie.startswith(session_cookie):
            # ePMP 4.6.2 keeps the session unless logout carries the web UI cookies.
            port = device.cookie_name.rpartition("_")[2]
            if f"; stok_{port}=stok-{device.session}" not in cookie:
                traffic.append("logout")
                return {"success": 0}, 200
            cookie = session_cookie
        if cookie != session_cookie:
            traffic.append("invalid-cookie")
            return {"success": 0}, 401
        self.headers.replace_header("Cookie", cookie.replace(device.cookie_name, "sysauth_fake"))
        traffic.append(endpoint)
        if endpoint == "config_export" and (
            fault == "expiry_twice" or (fault == "expiry_once" and device.session == 1)
        ):
            device.expires = None
        if endpoint == "logout" and "Content-Length" not in self.headers:
            return {"success": 0}, 411
        if endpoint == "logout" and fault == "logout_failed":
            return {"success": 0}, 200
        if endpoint == "logout" and fault == "logout_zero_released":
            device.expires = None
            release_reply.set()
            return {"success": 0}, 200
        if endpoint not in {"get_param", "config_export", "logout"}:
            return {"success": 0}, 404
        result = super().dispatch(form, image)
        if endpoint == "logout":
            release_reply.set()
        return result


def tls_context():
    context = ssl.SSLContext(ssl.PROTOCOL_TLS_SERVER)
    with tempfile.TemporaryDirectory(prefix="epmp-reader-") as directory:
        cert = Path(directory) / "fake.crt"
        key = Path(directory) / "fake.key"
        subprocess.run(
            ["openssl", "req", "-x509", "-newkey", "rsa:2048", "-nodes", "-days", "1",
             "-subj", "/CN=Fake ePMP", "-addext", "basicConstraints=critical,CA:FALSE",
             "-keyout", str(key), "-out", str(cert)],
            check=True, timeout=10, stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL,
        )
        context.load_cert_chain(cert, key)
    return context


with ThreadingHTTPServer((device.ip, 0), Handler) as server:
    device.cookie_name = f"sysauth_{device.ip}_{server.server_port}"
    server.socket = tls_context().wrap_socket(server.socket, server_side=True)
    thread = threading.Thread(target=server.serve_forever, kwargs={"poll_interval": 0.02})
    thread.start()
    try:
        print(f"{device.ip}:{server.server_port}", flush=True)
        sys.stdin.read()
    finally:
        release_reply.set()
        server.shutdown()
        thread.join()
        if fault in {
            "slow_login_body", "oversized_login_body", "slow_export",
            "offsite_redirect_path_token", "offsite_redirect_body_token",
        }:
            assert device.expires is None, "logout must release the session"
        print(json.dumps(traffic), flush=True)
