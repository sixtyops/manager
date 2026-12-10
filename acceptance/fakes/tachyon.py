"""Serve sanitized Tachyon AP captures."""

import json
from dataclasses import dataclass, field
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
    fingerprint: str = ""

    def handler(self) -> type[BaseHTTPRequestHandler]:
        system = _capture("ap_system")
        system["system"]["version"] = {"firmux": self.firmware}
        banks = _capture("cpe_bootbank")["reads"][0]["response"]
        banks["active"]["firmux"] = self.firmware
        zones = _capture("ap_zones")
        wireless = _capture("ap_wireless_status")
        # The AP-only fixture has no CPE endpoints to poll.
        wireless["wireless"]["peers"] = []
        for vap in wireless["wireless"]["vaps"]:
            vap["operationMode"] = "master"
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


@dataclass
class FakeTachyonConfig:
    config: dict
    firmware: str
    events: list
    collateral_change: bool = False
    refuse_dry_run: bool = False
    lose_readback: bool = False
    apply_dry_run: bool = False
    _readback_lost: bool = field(default=False, init=False)

    def handler(self):
        fake = self

        class Handler(FakeTachyon("127.0.0.1", fake.firmware).handler()):
            def setup(self):
                self.request.settimeout(2)
                super().setup()

            def do_POST(self):
                if self.path == "/cgi.lua/login":
                    self.rfile.read(int(self.headers["Content-Length"]))
                    return super().do_POST()
                if self.path not in ("/cgi.lua/config", "/cgi.lua/config?dry_run=true"):
                    return self.send_error(404)
                if self.headers.get("Cookie") != "token=fake-token":
                    return self.send_error(401)
                payload = json.loads(self.rfile.read(int(self.headers["Content-Length"])))
                if self.path.endswith("?dry_run=true"):
                    fake.events.append(("dry_run", payload))
                    if fake.apply_dry_run:
                        fake.config = payload
                    return self.reply(json.dumps({"success": not fake.refuse_dry_run}).encode())
                fake.events.append(("write", payload))
                fake.config = payload
                if fake.collateral_change:
                    fake.config = payload | {"extra": "unexpected"}
                self.reply(b'{"success":true}')

            def do_GET(self):
                if self.headers.get("Cookie") != "token=fake-token":
                    return self.send_error(401)
                if self.path == "/cgi.lua/config":
                    if fake.lose_readback and not fake._readback_lost and any(
                        event == "write" or (event == "dry_run" and fake.apply_dry_run)
                        for event, _ in fake.events
                    ):
                        fake._readback_lost = True
                        fake.events.append(("lost_readback", None))
                        return self.send_error(503)
                    fake.events.append(("read", fake.config))
                    return self.reply(json.dumps(fake.config).encode())
                if self.path == "/cgi.lua/status?type=wireless,zones":
                    body = json.loads(self.replies[("/cgi.lua/status", "wireless,zones")])
                    body["wireless"]["vaps"][0]["operationMode"] = "ap"
                    return self.reply(json.dumps(body).encode())
                return super().do_GET()

        return Handler
