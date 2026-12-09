"""Unverified Ubiquiti Wave fake endpoints for acceptance tests."""

import json
from dataclasses import dataclass, field
from http.server import BaseHTTPRequestHandler


@dataclass
class FakeWave:
    ip: str
    firmware: str = "1.0.0"
    token: str = "fake-wave-token"
    upgrade_state: str = "complete"
    stale_version_after_reboot: bool = True
    verified: bool = False
    rebooted: bool = False
    _pre_reboot_firmware: str = field(init=False)

    def __post_init__(self):
        self._pre_reboot_firmware = self.firmware

    def handler(self):
        device = self

        class Handler(BaseHTTPRequestHandler):
            def log_message(self, *_args):
                pass

            def reply(self, value, status=200):
                body = json.dumps(value).encode()
                self.send_response(status)
                self.send_header("Content-Type", "application/json")
                self.send_header("Content-Length", str(len(body)))
                self.send_header("Connection", "close")
                self.end_headers()
                self.wfile.write(body)

            def authorized(self):
                return self.headers.get("x-auth-token") == device.token

            def do_POST(self):
                if self.path == "/api/auth/login":
                    self.reply({"token": device.token})
                elif not self.authorized():
                    self.reply({"error": "unauthorized"}, 401)
                elif self.path == "/api/system/upgrade":
                    self.rfile.read(int(self.headers.get("Content-Length", "0")))
                    device.rebooted = True
                    self.reply({"accepted": True})
                elif self.path == "/api/system/reboot":
                    device.rebooted = True
                    self.reply({"accepted": True})
                else:
                    self.send_error(404)

            def do_GET(self):
                if not self.authorized():
                    self.reply({"error": "unauthorized"}, 401)
                elif self.path == "/api/configuration":
                    self.reply({"device": {"name": "fake-wave"}, "firmware": device.version()})
                elif self.path == "/api/system/upgrade/status":
                    self.reply({"status": device.upgrade_state})
                else:
                    self.send_error(404)

        return Handler

    def version(self):
        if self.rebooted and self.stale_version_after_reboot:
            return self._pre_reboot_firmware
        return self.firmware
