"""Unverified ePMP protocol fake. See equipment-provisioner at efa18df.

Identity follows provisioner/fingerprint.py. LuCI requests follow
docs/cambium-config.md and provisioner/handlers/cambium.py. The export and
upgrade sequences also follow bench-evidence/cambium/ePMP_4616/5.11.1/capture-summary.md.
"""

import json
from pathlib import Path
from email import policy
from email.parser import BytesParser
from http.cookies import SimpleCookie
from http.server import BaseHTTPRequestHandler
from threading import Lock
from time import monotonic, sleep
from urllib.parse import parse_qsl

LUCI = "/cgi-bin/luci"
RUNNING = "cambiumCurrentuImageVersion"
INACTIVE = "cambiumCurrentuImageIVersion"


class FakeEPMP:
    verified = False

    def __init__(self, ip, *, running="5.11.0", inactive="5.10.4", image_version="5.11.1",
                 role="SM", fault=None, clock=monotonic, reply_delay=0, production_read=False, firmware_bench=False):
        self.ip = ip
        self.running = self.initial_running = running
        self.reboot_login_refused = False
        self.inactive = inactive
        self.image_version = image_version
        self.fault = fault
        self.clock = clock
        self.reply_delay = reply_delay
        self.production_read = production_read
        self.firmware_bench = firmware_bench
        self.logout_count = 0
        self.write_requests = []
        self.sku, mode, ptp = {"SM": (53560, "2", "1"), "AP": (53264, "1", "0")}[role]
        self.config = {
            "systemConfigDeviceName": "fake-epmp",
            "wirelessInterfaceMode": mode,
            "wirelessInterfacePTPMode": ptp,
            "wirelessInterfaceProtocolMode": "1",
        }
        self.pending = None
        self.flash = "idle"
        self.flash_polls_remaining = 0
        self.session = 0
        self.expires = self.hold_until = None
        self.lock = Lock()

    def login(self, form):
        if self.fault == "html_login":
            return b"<!DOCTYPE html><html>Login</html>", 200, "text/html"
        now = self.clock()
        if (self.fault == "reboot_session_limit" and self.running != self.initial_running
                and not self.reboot_login_refused):
            self.reboot_login_refused = True
            return {"success": 0, "msg": "max_user_number_reached"}, 200
        if self.fault == "max_users":
            if self.hold_until is None:
                self.hold_until = now + 60
            if now < self.hold_until:
                return {"success": 0, "msg": "max_user_number_reached"}, 200
        if not (form.get("username") and form.get("password")):
            return {"success": 0, "msg": "auth_failed"}, 200
        self.session += 1
        self.expires = now + 900
        return {"stok": f"stok-{self.session}", "userRole": "admin"}, 200, "application/json", {
            "Set-Cookie": f"sysauth_fake=session-{self.session}; Path=/; Secure; HttpOnly",
        }

    def params(self, endpoint, form):
        if endpoint == "set_param":
            self.write_requests.append(endpoint)
            try:
                changes = json.loads(form["changed_elements"])["device_props"]
            except (KeyError, TypeError, ValueError):
                return {"success": 0}, 400
            if not isinstance(changes, dict) or not changes or changes.keys() & {RUNNING, INACTIVE}:
                return {"success": 0}, 400
            if self.pending is not None:
                return {"success": 0}, 409
            self.pending = changes
            if self.fault == "drop_after_apply":
                self.config.update(changes)
                self.pending = self.expires = None
                return None
            return {"success": 1}, 200

        template = {"config_id": "0"}
        if endpoint == "get_param":
            props = self.config | {RUNNING: self.running, INACTIVE: self.inactive}
            if self.production_read:
                props |= {
                    "cambiumDeviceSerialNumber": "fake-epmp-serial",
                    "systemConfigSerialNumber": "fake-epmp-serial",
                }
            if form.get("act") == "status" and form.get("applyStatusNeeded") == "true":
                template["applyFinished"] = int(self.pending is None)
                if self.pending is not None:
                    if self.fault == "incomplete_apply":
                        self.pending.pop("wirelessInterfaceSSID", None)
                    self.config.update(self.pending)
                    self.pending = None
            elif form.get("act") not in {"config_regular", "status"}:
                return {"success": 0}, 400
        else:
            malformed = {"empty_export": b"", "malformed_export": b"{"}
            if self.fault in malformed:
                return malformed[self.fault], 200
            props = self.config.copy()
            if self.production_read:
                fixture = json.loads(
                    (Path(__file__).resolve().parents[2] / "rust/src/devices/cambium/native_export.json")
                    .read_text()
                )
                props = fixture["device_props"] | props | {
                    "cambiumDeviceSerialNumber": "fake-epmp-serial",
                    "systemConfigSerialNumber": "fake-epmp-serial",
                }
        return {"success": 1, "device_props": props, "template_props": template}, 200

    def firmware(self, endpoint, form, image):
        modern = tuple(map(int, self.running.split(".")[:2])) >= (5, 11)
        upload, status = (
            ("upload_sw_image_local", "get_upgrade_status") if modern
            else ("local_upload_image", "get_upload_status")
        )
        if endpoint == upload:
            expected = f"fake-ePMP-{self.image_version}".encode()
            if image != expected or self.fault == "upload_failure":
                return {"success": 0, "error": 1}, 200
            if self.flash != "idle":
                return {"success": 0}, 409
            self.flash = "uploaded" if modern else "flashing"
            self.flash_polls_remaining = 2
            return {"success": 1}, 200
        if modern and endpoint in {"upgrade_sw_image_local", status}:
            if form.get("type") != "device" or form.get("debug") != "true":
                return {"success": 0}, 400
            if endpoint == "upgrade_sw_image_local":
                if self.flash != "uploaded":
                    return {"success": 0}, 409
                self.flash = "flashing"
                return {"success": 1}, 200
        if endpoint == status:
            if self.flash == "flashing":
                if self.flash_polls_remaining:
                    self.flash_polls_remaining -= 1
                    return {"success": 1, "status": 0}, 200
                self.inactive = self.image_version
                self.flash = "ready"
            return {"success": 1, "status": 7 if self.flash == "ready" else 0}, 200
        if endpoint == "reboot":
            if self.flash == "ready" and self.fault != "no_activation":
                self.running, self.inactive = self.inactive, self.running
                if self.fault == "short_running_version":
                    self.running = self.running.removesuffix(".0")
            if self.fault == "wrong_inactive":
                self.inactive = "5.9.9"
            self.flash = "idle"
            self.expires = None
            return {"success": 1}, 200
        return {"success": 0}, 404

    def handler(self):
        device = self

        class Handler(BaseHTTPRequestHandler):
            def log_message(self, *_args):
                pass

            def reply(self, value, status=200, content_type="application/json", headers=None):
                body = value if isinstance(value, bytes) else json.dumps(value).encode()
                self.send_response(status)
                self.send_header("Content-Type", content_type)
                self.send_header("Content-Length", str(len(body)))
                for name, value in (headers or {}).items():
                    self.send_header(name, value)
                self.end_headers()
                self.wfile.write(body)

            def do_GET(self):
                if self.path != "/js/cambium_sku.js":
                    return self.reply({"success": 0}, 404)
                with device.lock:
                    sku = f"window.sku = {device.sku};\n"
                    version = f"window.cambiumFWVersion = 'Version {device.running}';\n"
                self.reply((sku + version).encode(), content_type="application/javascript")

            def do_POST(self):
                body = self.rfile.read(int(self.headers.get("Content-Length", "0")))
                content_type = self.headers.get("Content-Type", "")
                form, image = {}, None
                if content_type.startswith("multipart/form-data"):
                    parts = BytesParser(policy=policy.default).parsebytes(
                        f"Content-Type: {content_type}\r\n\r\n".encode() + body
                    )
                    image = next((part.get_payload(decode=True) for part in parts.iter_parts()
                                  if part.get_param("name", header="content-disposition") == "image"), None)
                else:
                    form = dict(parse_qsl(body.decode(errors="replace")))
                with device.lock:
                    result = self.dispatch(form, image)
                if result is not None:
                    sleep(device.reply_delay)
                    self.reply(*result)

            def dispatch(self, form, image):
                if self.path == LUCI:
                    return device.login(form)
                prefix = f"{LUCI}/;stok="
                token, _, endpoint = self.path.removeprefix(prefix).partition("/admin/")
                if endpoint in {"set_param", "upload_sw_image_local", "local_upload_image", "upgrade_sw_image_local", "reboot"}:
                    device.write_requests.append(endpoint)
                if not self.path.startswith(prefix) or not endpoint:
                    return {"success": 0}, 404
                cookie = SimpleCookie(self.headers.get("Cookie", "")).get("sysauth_fake")
                if (device.expires is None or device.clock() >= device.expires
                        or token != f"stok-{device.session}"
                        or cookie is None or cookie.value != f"session-{device.session}"):
                    return {"success": 0}, 401
                if endpoint == "logout":
                    if device.firmware_bench:
                        port = self.server.server_port
                        cookies = SimpleCookie(self.headers.get("Cookie", ""))
                        if (form.get("debug") != "0"
                                or cookies.get(f"stok_{port}") is None
                                or cookies[f"stok_{port}"].value != token
                                or cookies.get(f"usernameType_{port}") is None
                                or cookies[f"usernameType_{port}"].value != "admin"):
                            return {"success": 0}, 200
                    device.logout_count += 1
                    device.expires = None
                    return {"success": 1}, 200
                if endpoint in {"get_param", "set_param", "config_export"}:
                    return device.params(endpoint, form)
                return device.firmware(endpoint, form, image)

        return Handler
