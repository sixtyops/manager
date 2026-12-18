"""Serve a fake Tachyon TNS-100 switch for the Rust firmware engine tests.

The switch serves login, system status without uptime, bootbank, update,
the live-shaped config export and the ethernet and interfaces status reads
for port health. Wireless endpoints return 404 and count as violations.
"""

import json
from email import policy
from email.parser import BytesParser
from http.server import BaseHTTPRequestHandler
from pathlib import Path
from threading import Lock
from urllib.parse import parse_qs, urlsplit

MODEL = "TNS-100"
SERIAL = "fake-tns-serial"
UPDATE = "/cgi.lua/update"
BOOTBANK = "/cgi.lua/bootbank"
STATUS = "/cgi.lua/status"
CONFIG = "/cgi.lua/config"
CONFIG_FIXTURE = Path(__file__).resolve().parents[2] / "tests/fixtures/tachyon/switch_config.json"
REBOOT_DROPS = 2
PORTS = ("eth0", "eth1", "eth2", "eth3", "eth4", "eth5")
LINKED = ("eth0", "eth1", "eth2", "eth3")
STEP = 1000


class FakeSwitch:
    """Faults: none, quiet, stage_lost_reply, lost_reply, stuck, wrong_serial, flap,
    no_config, no_ports, port_down, idle, rx_only.

    `quiet` reboots between reconnect probes, so no outage is seen.
    `no_config` has no config export. `no_ports` has no port status. After reboot, `port_down` loses eth1 link,
    `idle` stops all counters and `rx_only` stops TX counters.
    """

    def __init__(self, running, target, fault):
        self.running = running
        self.target = target
        self.fault = fault
        self.active = [1, running]
        self.backup = [2, running]
        self.staged = False
        self.drops = 0
        self.serial = SERIAL
        self.flap_reads = None
        self.lock = Lock()
        self.rebooted = False
        self.counters = {name: [10 * STEP, 20 * STEP] for name in PORTS}
        # Writes and every request outside the switch allowlist.
        self.write_requests = []
        # Logins, system reads with the reported version, and bootbank reads.
        self.reads = []

    def link(self, name):
        if self.rebooted and self.fault == "port_down" and name == "eth1":
            return False
        return name in LINKED

    def ethernet(self):
        return {"ethernet": {"ports": {
            name: {"name": name, "link": self.link(name), "mac": "<MAC_REDACTED>"}
            for name in PORTS
        }}}

    def interfaces(self):
        after = self.rebooted
        for name in PORTS:
            if not self.link(name) or (after and self.fault == "idle"):
                continue
            self.counters[name][0] += STEP
            if not (after and self.fault == "rx_only"):
                self.counters[name][1] += STEP
        body = {name: {"type": "wired", "rx_bytes": rx, "tx_bytes": tx}
                for name, (rx, tx) in self.counters.items()}
        body["br-wan"] = {"rx_bytes": 1, "tx_bytes": 1}
        return {"interfaces": body}

    def reboot(self):
        self.rebooted = True
        if self.fault != "stuck":
            self.active, self.backup = [self.backup[0], self.target], self.active
            self.running = self.target
        if self.fault == "wrong_serial":
            self.serial = "other-tns-serial"
        if self.fault == "flap":
            self.flap_reads = 0
        self.drops = 0 if self.fault in ("stuck", "quiet") else REBOOT_DROPS

    def system(self):
        version = self.running
        if self.flap_reads is not None:
            self.flap_reads += 1
            if self.flap_reads > 1:
                version = self.backup[1]
        self.reads.append(f"system {version}")
        return {"system": {"model": MODEL, "serial": self.serial,
                           "version": {"firmux": version}}}

    def handler(self):
        device = self

        class Handler(BaseHTTPRequestHandler):
            def log_message(self, *_args):
                pass

            def drop(self):
                # Close without a reply, like a switch that starts to reboot.
                self.close_connection = True

            def parse_request(self):
                if not super().parse_request():
                    return False
                with device.lock:
                    if device.drops > 0:
                        device.drops -= 1
                        self.drop()
                        return False
                return True

            def reply(self, body, *, status=200, cookie=None):
                self.close_connection = True
                data = json.dumps(body).encode()
                self.send_response(status)
                self.send_header("Content-Type", "application/json")
                self.send_header("Content-Length", str(len(data)))
                self.send_header("Connection", "close")
                if cookie:
                    self.send_header("Set-Cookie", cookie)
                self.end_headers()
                self.wfile.write(data)

            def reject(self):
                with device.lock:
                    device.write_requests.append(f"{self.command} {self.path}")
                self.reply({"error": "not found"}, status=404)

            def do_GET(self):
                url = urlsplit(self.path)
                kind = parse_qs(url.query).get("type", [""])[0]
                with device.lock:
                    if url.path == STATUS and kind == "system":
                        body = device.system()
                    elif url.path == STATUS and kind in ("ethernet", "interfaces"):
                        if device.fault == "no_ports":
                            body = {"error": "not found"}
                        elif kind == "ethernet":
                            body = device.ethernet()
                        else:
                            body = device.interfaces()
                    elif url.path == CONFIG and not url.query and device.fault != "no_config":
                        device.reads.append("config")
                        body = json.loads(CONFIG_FIXTURE.read_text())
                    elif url.path == BOOTBANK and not url.query:
                        device.reads.append("bootbank")
                        body = {
                            "active": dict(zip(("bootbank", "firmux"), device.active)),
                            "backup": dict(zip(("bootbank", "firmux"), device.backup)),
                        }
                    else:
                        body = None
                if body is None:
                    self.reject()
                else:
                    self.reply(body)

            def do_PUT(self):
                if self.path != UPDATE:
                    self.reject()
                    return
                body = self.rfile.read(int(self.headers["Content-Length"]))
                mime = BytesParser(policy=policy.default).parsebytes(
                    b"Content-Type: " + self.headers["Content-Type"].encode("ascii")
                    + b"\r\n\r\n" + body
                )
                parts = {part.get_param("name", header="Content-Disposition"): part
                         for part in mime.iter_parts()}
                image, force = parts.get("fw"), parts.get("force")
                ok = image is not None and force is not None and str(force.get_content()) == "false"
                with device.lock:
                    device.write_requests.append(f"PUT {UPDATE} {image.get_filename() if image else ''}")
                    if ok:
                        device.staged = True
                        device.backup = [device.backup[0], device.target]
                if ok and device.fault == "stage_lost_reply":
                    self.drop()
                    return
                self.reply({} if ok else {"error": "invalid upload"})

            def do_POST(self):
                if self.path == "/cgi.lua/login":
                    self.rfile.read(int(self.headers.get("Content-Length", 0)))
                    with device.lock:
                        device.reads.append("login")
                    self.reply({}, cookie="token=fake-token; Path=/")
                    return
                if self.path != UPDATE:
                    self.reject()
                    return
                body = self.rfile.read(int(self.headers.get("Content-Length", 0)))
                try:
                    valid = json.loads(body) == {"reset": False, "force": False}
                except json.JSONDecodeError:
                    valid = False
                with device.lock:
                    device.write_requests.append(f"POST {UPDATE}")
                    valid = valid and device.staged
                    if valid:
                        device.reboot()
                if not valid:
                    self.reply({"error": "invalid update"})
                    return
                if device.fault == "lost_reply":
                    self.drop()
                    return
                self.reply({})

            do_DELETE = reject
            do_PATCH = reject

        return Handler
