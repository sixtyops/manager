"""Unverified ePMP protocol fake. See equipment-provisioner at efa18df.

Identity follows provisioner/fingerprint.py. LuCI requests follow
docs/cambium-config.md and provisioner/handlers/cambium.py. See the export in
bench-evidence/cambium/ePMP_4616/5.11.1/capture-summary.md.
"""

import json
from http.cookies import SimpleCookie
from http.server import BaseHTTPRequestHandler
from threading import Lock
from time import monotonic
from urllib.parse import parse_qsl

LUCI = "/cgi-bin/luci"
RUNNING = "cambiumCurrentuImageVersion"
INACTIVE = "cambiumCurrentuImageIVersion"


class FakeEPMP:
    verified = False

    def __init__(self, ip, *, running="5.11.0", inactive="5.10.4", role="SM"):
        self.ip = ip
        self.running = running
        self.inactive = inactive
        self.sku, mode, ptp = {"SM": (53560, "2", "1"), "AP": (53264, "1", "0")}[role]
        self.config = {
            "systemConfigDeviceName": "fake-epmp",
            "wirelessInterfaceMode": mode,
            "wirelessInterfacePTPMode": ptp,
            "wirelessInterfaceProtocolMode": "1",
        }
        self.pending = None
        self.session = 0
        self.expires = None
        self.lock = Lock()

    def login(self, form):
        if not (form.get("username") and form.get("password")):
            return {"success": 0, "msg": "auth_failed"}, 200
        self.session += 1
        self.expires = monotonic() + 900
        return {"stok": f"stok-{self.session}"}, 200, "application/json", {
            "Set-Cookie": f"sysauth_fake=session-{self.session}; Path=/; Secure; HttpOnly",
        }

    def params(self, endpoint, form):
        if endpoint == "set_param":
            try:
                changes = json.loads(form["changed_elements"])["device_props"]
            except (KeyError, TypeError, ValueError):
                return {"success": 0}, 400
            if not isinstance(changes, dict) or not changes or changes.keys() & {RUNNING, INACTIVE}:
                return {"success": 0}, 400
            if self.pending is not None:
                return {"success": 0}, 409
            self.pending = changes
            return {"success": 1}, 200

        template = {"config_id": "0"}
        if endpoint == "get_param":
            props = self.config | {RUNNING: self.running, INACTIVE: self.inactive}
            if form.get("act") == "status" and form.get("applyStatusNeeded") == "true":
                template["applyFinished"] = int(self.pending is None)
                if self.pending is not None:
                    self.config.update(self.pending)
                    self.pending = None
            elif form.get("act") not in {"config_regular", "status"}:
                return {"success": 0}, 400
        else:
            props = self.config.copy()
        return {"success": 1, "device_props": props, "template_props": template}, 200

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
                form = dict(parse_qsl(body.decode(errors="replace")))
                with device.lock:
                    result = self.dispatch(form)
                self.reply(*result)

            def dispatch(self, form):
                if self.path == LUCI:
                    return device.login(form)
                prefix = f"{LUCI}/;stok="
                token, _, endpoint = self.path.removeprefix(prefix).partition("/admin/")
                if not self.path.startswith(prefix) or not endpoint:
                    return {"success": 0}, 404
                cookie = SimpleCookie(self.headers.get("Cookie", "")).get("sysauth_fake")
                if (device.expires is None or monotonic() >= device.expires
                        or token != f"stok-{device.session}"
                        or cookie is None or cookie.value != f"session-{device.session}"):
                    return {"success": 0}, 401
                if endpoint == "logout":
                    device.expires = None
                    return {"success": 1}, 200
                if endpoint in {"get_param", "set_param", "config_export"}:
                    return device.params(endpoint, form)
                return {"success": 0}, 404

        return Handler
