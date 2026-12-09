"""Fixture-backed Tachyon AP fake."""

import json
from http.server import BaseHTTPRequestHandler
from pathlib import Path

from .server import FakeServer

FIXTURES = Path(__file__).resolve().parents[2] / "tests" / "fixtures" / "tachyon"


class _Handler(BaseHTTPRequestHandler):
    protocol_version = "HTTP/1.1"
    firmware = "1.0.0"

    def log_message(self, *_args):
        pass

    def reply(self, body):
        self.send_response(200)
        self.send_header("Content-Type", "application/json")
        self.send_header("Content-Length", str(len(body)))
        self.end_headers()
        self.wfile.write(body)

    def do_POST(self):
        if self.path == "/cgi.lua/login":
            self.send_response(200)
            self.send_header("Set-Cookie", "token=fake-token; Path=/")
            self.send_header("Content-Length", "2")
            self.end_headers()
            self.wfile.write(b"{}")
        else:
            self.send_error(404)

    def do_GET(self):
        if self.path.startswith("/cgi.lua/status"):
            kind = self.path.partition("type=")[2]
            filename = {"system": "ap_system.json", "zones": "ap_zones.json", "interfaces": "ap_interfaces.json"}.get(kind)
            if not filename:
                self.send_error(404)
                return
            data = json.loads((FIXTURES / filename).read_text())
            if kind == "system":
                data["system"]["version"] = {"firmux": self.firmware}
            self.reply(json.dumps(data).encode())
        elif self.path.startswith("/cgi.lua/bootbank"):
            self.reply((FIXTURES / "cpe_bootbank.json").read_bytes())
        else:
            self.send_error(404)


class FakeTachyon:
    """Serve a sanitized AP capture on the Manager device port."""

    def __init__(self, workspace: Path, *, firmware="1.0.0"):
        handler = type("TachyonHandler", (_Handler,), {"firmware": firmware})
        self.server = FakeServer(workspace, handler)

    @property
    def ip(self):
        return "127.0.0.1"

    def close(self):
        self.server.close()

    def __enter__(self):
        return self

    def __exit__(self, *_args):
        self.close()
