"""Serve firmware updates and record allowlisted Tachyon HTTPS traffic."""

import json
from email import policy
from email.parser import BytesParser
from ipaddress import ip_address
from pathlib import Path
from urllib.parse import urlsplit

from .tachyon import FakeTachyon


UPDATE = "/cgi.lua/update"
REBOOT = "/cgi.lua/reboot"
BOOTBANK = "/cgi.lua/bootbank"


def firmware_handler(ip, requests, *, model="TNA-301", version="1.0.0",
                     peer=None, reject_upload=lambda: False, on_upload=lambda: None,
                     write_attempts=None, strict_update=False, fail_config_read=False,
                     role="ap", reboot_delay_reads=0, installed_version=None, system_reads=None,
                     on_reboot=lambda: None, rebooted_serial=None):
    base = FakeTachyon(ip, version).handler()
    active, backup = [1, version], [2, version]
    uptime = 2**30
    uploaded = None
    pending_version = None
    pre_reboot_reads = 0
    number = int(ip_address(ip)) & 0xff
    mac = f"02:00:00:00:01:{number:02x}"
    radio = f"02:00:00:00:02:{number:02x}"
    interfaces = json.loads(base.replies["/cgi.lua/status", "interfaces"])
    for name in ("eth0", "br-wan", "br-wan.12"):
        interfaces["interfaces"][name]["mac_address"] = mac
    interfaces["interfaces"]["wlan0"] = {"mac_address": radio}
    wireless = json.loads(base.replies["/cgi.lua/status", "wireless,zones"])
    if role == "cpe":
        for vap in wireless["wireless"]["vaps"]:
            vap["operationMode"] = "station"
    wireless["wireless"]["radios"] = {"wlan0": {"mac": radio}}
    if peer:
        wireless["wireless"]["peers"] = [{
            "ipv4": peer, "mac": f"02:00:00:00:02:{int(peer.rsplit('.', 1)[1]):02x}",
            "model": "TNA-301", "fw": "1.0.0", "rxPower": -55,
        }]
    base.replies.update({
        ("/cgi.lua/status", "interfaces"): json.dumps(interfaces).encode(),
        ("/cgi.lua/status", "wireless,zones"): json.dumps(wireless).encode(),
    })

    reads = {path for path, _ in base.replies} | {BOOTBANK}

    class FirmwareHandler(base):
        def parse_request(self):
            if not super().parse_request():
                return False
            path = urlsplit(self.path).path
            if write_attempts is not None and not (
                (self.command == "GET" and path in reads)
                or (self.command == "POST" and path == "/cgi.lua/login")
            ):
                write_attempts.append((ip, self.command, path))
            return True

        def finish_update(self):
            nonlocal uptime, active, backup, pending_version
            active, backup = [backup[0], pending_version], active
            uptime //= 2
            pending_version = None
            on_reboot()

        def do_GET(self):
            nonlocal pre_reboot_reads
            banks = (tuple(active), tuple(backup)) if self.path == BOOTBANK else None
            if self.path == "/cgi.lua/status?type=system":
                if pending_version is not None:
                    if pre_reboot_reads == 0:
                        self.finish_update()
                    else:
                        pre_reboot_reads -= 1
                if system_reads is not None:
                    system_reads.append((len(requests), active[1], uptime))
            requests.append((ip, "GET", self.path, banks))
            fail_config = (fail_config_read.get("value", False) if isinstance(fail_config_read, dict)
                           else fail_config_read[0] if isinstance(fail_config_read, list)
                           else fail_config_read)
            if self.path == "/cgi.lua/config":
                if fail_config:
                    self.send_error(500)
                else:
                    config = json.loads(base.replies[("/cgi.lua/config", "")])
                    config["system"] = {"users": [{"username": "operator"}]}
                    config["services"] = {"snmp": {"enabled": False}}
                    self.reply(json.dumps(config).encode())
            elif self.path == "/cgi.lua/status?type=system":
                self.reply(json.dumps({"system": {
                    "model": model,
                    "serial": (rebooted_serial if rebooted_serial and uptime < 2**30
                               else f"acceptance-{number}"),
                    "version": {"firmux": active[1]}, "uptime": uptime,
                }}).encode())
            elif self.path == BOOTBANK:
                self.reply(json.dumps({
                    "active": dict(zip(("bootbank", "firmux"), active)),
                    "backup": dict(zip(("bootbank", "firmux"), backup)),
                }).encode())
            else:
                super().do_GET()

        def do_PUT(self):
            nonlocal uploaded
            if self.path != UPDATE:
                self.send_error(404)
                return
            body = self.rfile.read(int(self.headers["Content-Length"]))
            content_type = self.headers["Content-Type"].encode("ascii")
            mime = BytesParser(policy=policy.default).parsebytes(
                b"Content-Type: " + content_type + b"\r\n\r\n" + body
            )
            parts = list(mime.iter_parts())
            image = next((part for part in parts
                          if part.get_param("name", header="Content-Disposition") == "fw"), None)
            force = next((str(part.get_content()) for part in parts
                          if part.get_param("name", header="Content-Disposition") == "force"), None)
            uploaded = image.get_filename() if image else None
            requests.append((ip, "PUT", UPDATE, uploaded))
            on_upload()
            rejected = reject_upload() or image is None or (strict_update and force != "false")
            self.reply(b'{"error":"fake upload rejected"}' if rejected else b"{}")

        def do_POST(self):
            nonlocal uptime, pending_version, pre_reboot_reads
            if self.path not in (UPDATE, REBOOT):
                super().do_POST()
                return
            body = self.rfile.read(int(self.headers.get("Content-Length", 0)))
            requests.append((ip, "POST", self.path, None))
            if self.path == UPDATE:
                if strict_update:
                    try:
                        payload = json.loads(body)
                    except (TypeError, json.JSONDecodeError):
                        payload = {}
                    if payload != {"reset": False, "force": False}:
                        self.reply(b'{"error":"invalid update options"}')
                        return
                if uploaded is None:
                    self.reply(b'{"error":"missing upload"}')
                    return
                version, revision, *_ = Path(uploaded).stem.split("-")[2:]
                pending_version = installed_version or f"{version}.{revision.removeprefix('r')}"
                pre_reboot_reads = reboot_delay_reads
                if pre_reboot_reads == 0:
                    self.finish_update()
            else:
                uptime //= 2
            self.reply(b"{}")

    return FirmwareHandler
