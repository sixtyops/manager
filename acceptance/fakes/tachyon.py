"""Serve sanitized Tachyon AP captures."""

import json
from dataclasses import dataclass
from http.cookies import SimpleCookie
from http.server import BaseHTTPRequestHandler
from pathlib import Path
from urllib.parse import parse_qs, urlsplit

FIXTURES = Path(__file__).resolve().parents[2] / "tests" / "fixtures" / "tachyon"


def _capture(name):
    return json.loads((FIXTURES / f"{name}.json").read_text())


class _Handler(BaseHTTPRequestHandler):
    replies: dict[tuple[str, str], bytes]

    def log_message(self, *_args):
        pass

    def reply(self, body, *, cookie=None):
        self.close_connection = True
        self.send_response(200)
        self.send_header("Content-Type", "application/json")
        self.send_header("Content-Length", str(len(body)))
        self.send_header("Connection", "close")
        if cookie:
            self.send_header("Set-Cookie", cookie)
        self.end_headers()
        self.wfile.write(body)

    def do_POST(self):
        if self.path == "/cgi.lua/login":
            self.reply(b"{}", cookie="token=fake-token; Path=/")
        else:
            self.send_error(404)

    def do_GET(self):
        cookie = SimpleCookie(self.headers.get("Cookie", "")).get("token")
        if cookie is None or cookie.value != "fake-token":
            self.send_error(401)
            return
        url = urlsplit(self.path)
        kind = parse_qs(url.query).get("type", [""])[0]
        body = self.replies.get((url.path, kind))
        if body is None:
            self.send_error(404)
        else:
            self.reply(body)


@dataclass(frozen=True)
class FakeTachyon:
    ip: str
    firmware: str = "1.0.0"

    model = "TNA-301"

    def handler(self) -> type[BaseHTTPRequestHandler]:
        system = _capture("ap_system")
        system["system"]["model"] = self.model
        system["system"]["serial"] = f"acceptance-{self.ip}"
        system["system"]["version"] = {"firmux": self.firmware}
        banks = _capture("cpe_bootbank")["reads"][0]["response"]
        banks["active"]["firmux"] = self.firmware
        zones = _capture("ap_zones")
        wireless = _capture("ap_wireless_status")
        # The AP-only fixture has no CPE endpoints to poll.
        wireless["wireless"]["peers"] = []
        for vap in wireless["wireless"]["vaps"]:
            vap["operationMode"] = "ap"
        status_path = "/cgi.lua/status"
        replies = {
            (status_path, "system"): system,
            (status_path, "zones"): zones,
            (status_path, "interfaces"): _capture("ap_interfaces"),
            (status_path, "wireless,zones"): wireless | zones,
            ("/cgi.lua/bootbank", ""): banks,
            ("/cgi.lua/config", ""): _capture("management_zone_dhcp"),
        }
        return type("TachyonHandler", (_Handler,), {
            "replies": {key: json.dumps(body).encode() for key, body in replies.items()},
        })
