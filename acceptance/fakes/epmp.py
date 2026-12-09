"""Unverified Cambium ePMP fake endpoints for acceptance tests."""

import json
from dataclasses import dataclass
from http.server import BaseHTTPRequestHandler
from urllib.parse import parse_qs, urlsplit


@dataclass
class FakeEPMP:
    ip: str
    firmware: str = "4.8.0"
    version: str = "4.8.0"
    active_bank: int = 1
    upload_paths: tuple[str, str] = ("/cgi-bin/upgrade.cgi", "/cgi-bin/firmware_upload.cgi")
    verified: bool = False

    def handler(self):
        device = self

        class Handler(BaseHTTPRequestHandler):
            def log_message(self, *_args):
                pass

            def reply(self, value, status=200, content_type="application/json", headers=()):
                body = value if isinstance(value, bytes) else json.dumps(value).encode()
                self.send_response(status)
                self.send_header("Content-Type", content_type)
                self.send_header("Content-Length", str(len(body)))
                self.send_header("Connection", "close")
                for name, value in headers:
                    self.send_header(name, value)
                self.end_headers()
                self.wfile.write(body)

            def do_POST(self):
                if self.path.startswith("/admin/login"):
                    self.reply(b"ok", content_type="text/plain", headers=(("Set-Cookie", "sysauth=fake-auth; Path=/"), ("Set-Cookie", "stok=fake-stok; Path=/")))
                    return
                if self.path in device.upload_paths:
                    self.rfile.read(int(self.headers.get("Content-Length", "0")))
                    self.reply({"success": True})
                    return
                self.send_error(404)

            def do_GET(self):
                parsed = urlsplit(self.path)
                if parsed.path == "/admin/config_export":
                    self.reply({"config": {"device": {"name": "fake-epmp"}}})
                elif parsed.path == "/admin/status":
                    self.reply({"version": device.version, "firmware": device.firmware,
                                "active_bank": device.active_bank,
                                "inactive_bank": 3 - device.active_bank})
                elif parsed.path == "/admin/param":
                    params = parse_qs(parsed.query)
                    self.reply({key: values[0] for key, values in params.items()})
                else:
                    self.send_error(404)

        return Handler
