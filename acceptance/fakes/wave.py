"""Unverified Ubiquiti Wave fake endpoints for acceptance tests."""

import json
import socket
from dataclasses import dataclass, field
from email import policy
from email.parser import BytesParser
from http.server import BaseHTTPRequestHandler
from threading import RLock
from time import monotonic, sleep
from uuid import uuid4

API = "/api/v1.0"
LOGIN = f"{API}/user/login"
CONFIG = f"{API}/system/airos/configuration"
UPGRADE = f"{API}/system/upgrade"
REBOOT = f"{API}/system/reboot"
SUCCESS = {"error": 0, "statusCode": 200}


def json_object(body):
    try:
        value = json.loads(body)
    except ValueError:
        return None
    return value if isinstance(value, dict) else None


def multipart_image(content_type, body):
    message = BytesParser(policy=policy.default).parsebytes(
        f"Content-Type: {content_type}\r\n\r\n".encode() + body
    )
    if message.get_content_type() == "multipart/form-data" and not message.defects:
        for part in message.iter_parts():
            if (part.get_content_disposition() == "form-data"
                    and part.get_param("name", header="content-disposition") == "file"
                    and part.get_filename()):
                return part.get_payload(decode=True)
    return None


@dataclass
class FakeWave:
    ip: str
    firmware: str = "2.3.4"
    target_version: str = "2.4.0"
    session_ttl: float = 60
    configuration_read: str = "normal"
    disconnect_after_apply: bool = False
    slow_login: bool = False
    unconfirmed_activation: bool = False
    ap_mode: bool = False
    serial_number: str = "fake-wave-serial"
    extra_config: dict | None = None
    system_cfg: bytes | None = None
    initial_upgrade: dict | None = field(default_factory=lambda: {"status": "idle"})
    reject_firmware_upload: bool = False
    verified: bool = False
    write_requests: list[str] = field(default_factory=list)
    requests: list[str] = field(default_factory=list)

    lock: RLock = field(default_factory=RLock, init=False, repr=False, compare=False)

    def handler(self):
        device = self
        identity = {"family": "wave", "model": "Wave-Nano"}
        configuration = {
            "system": {"hostname": "fake-wave"},
            "wireless": {"interfaces": [{"apMode": self.ap_mode, "ptpMode": False}]},
        }
        if self.extra_config:
            configuration.update(self.extra_config)
        running = self.firmware
        stale = None
        token = None
        expires_at = 0
        upgrade = self.initial_upgrade
        incomplete = False

        class Handler(BaseHTTPRequestHandler):
            def log_message(self, *_args):
                pass

            def reply(self, value, status=200, *, content_type="application/json", token=None):
                body = value if isinstance(value, bytes) else json.dumps(value).encode()
                self.send_response(status)
                self.send_header("Content-Type", content_type)
                self.send_header("Content-Length", str(len(body)))
                self.send_header("Connection", "close")
                if token is not None:
                    self.send_header("x-auth-token", token)
                self.end_headers()
                self.wfile.write(body)

            def dispatch(self):
                try:
                    length = int(self.headers.get("Content-Length", "0"))
                except ValueError:
                    return self.reply({"error": "invalid content length"}, 400)
                if not 0 <= length <= 65535:
                    return self.reply({"error": "body too large"}, 413)
                body = self.rfile.read(length)
                if len(body) != length:
                    return self.reply({"error": "incomplete body"}, 400)
                if self.command == "POST" and self.path == LOGIN and device.slow_login:
                    sleep(0.4)
                with device.lock:
                    self.route(body)

            do_GET = do_POST = do_PUT = dispatch

            def route(self, body):
                nonlocal token, expires_at, configuration, incomplete, running, stale, upgrade
                request = self.command, self.path
                device.requests.append(f"{self.command} {self.path}")
                if request == ("POST", f"{API}/user/logout"):
                    if token is None or self.headers.get("x-auth-token") != token:
                        return self.reply({"error": "unauthorized"}, 401)
                    token = None
                    return self.reply(b"", 204)
                if request in {
                    ("POST", f"{UPGRADE}/discard"), ("POST", f"{UPGRADE}/direct"),
                    ("POST", REBOOT),
                }:
                    device.write_requests.append(f"{self.command} {self.path}")
                if request == ("GET", f"{API}/public/device"):
                    return self.reply({"identification": identity})
                if request == ("POST", LOGIN):
                    if (self.headers.get_content_type() != "application/json"
                            or json_object(body) != {"username": "admin", "password": "fake"}):
                        return self.reply(b"<html>Login failed</html>", content_type="text/html")
                    token = uuid4().hex
                    expires_at = monotonic() + device.session_ttl
                    return self.reply({}, token=token)
                if token is None or self.headers.get("x-auth-token") != token or monotonic() >= expires_at:
                    return self.reply({"error": "unauthorized"}, 401)

                if request == ("GET", CONFIG):
                    if device.system_cfg is not None:
                        return self.reply(device.system_cfg, content_type="text/plain")
                    if device.configuration_read == "empty":
                        return self.reply(b"")
                    if device.configuration_read == "malformed":
                        return self.reply(b"{")
                    if incomplete:
                        incomplete = False
                        return self.reply({"system": configuration["system"]})
                    return self.reply(configuration)
                if request == ("PUT", CONFIG):
                    device.write_requests.append("PUT " + CONFIG)
                    update = json_object(body)
                    if not update or not all(isinstance(section, dict) for section in update.values()):
                        return self.reply({"error": "expected nested configuration"}, 400)
                    configuration.update(update)
                    incomplete = device.configuration_read == "incomplete"
                    if device.disconnect_after_apply:
                        socket.socket.shutdown(self.connection, socket.SHUT_RDWR)
                        return
                    return self.reply(SUCCESS)

                if request == ("GET", f"{API}/device"):
                    version = stale if stale is not None else running
                    stale = None
                    return self.reply({"identification": {
                        **identity, "firmwareVersion": version,
                        "serialNumber": device.serial_number,
                    }})
                if request == ("POST", f"{UPGRADE}/discard"):
                    if self.headers.get("Content-Length") is None:
                        return self.reply({"error": "content length required"}, 411)
                    if body:
                        return self.reply({"error": "expected empty body"}, 400)
                    upgrade = {"status": "idle"}
                    return self.reply(SUCCESS)
                if request == ("POST", f"{UPGRADE}/direct"):
                    if device.reject_firmware_upload:
                        return self.reply({"status": "failed"}, 413)
                    image = multipart_image(self.headers.get("Content-Type", ""), body)
                    if not image:
                        return self.reply({"error": "expected multipart file"}, 400)
                    if image == b"wave-image":
                        upgrade = {"status": "finished", "progressPercent": 100,
                                   "metadata": {"version": device.target_version}}
                    else:
                        upgrade = {"status": "failed", "failureReason": "FIRMWARE_INCOMPATIBLE"}
                    return self.reply(SUCCESS)
                if request == ("GET", UPGRADE):
                    if upgrade is None:
                        return self.reply({}, 404)
                    return self.reply(upgrade)
                if request == ("POST", REBOOT):
                    if json_object(body) != {"timeout": 0}:
                        return self.reply({"error": "expected timeout 0"}, 400)
                    token = None
                    if upgrade is not None and upgrade.get("status") == "finished":
                        if not device.unconfirmed_activation:
                            stale, running = running, device.target_version
                        upgrade = {"status": "idle"}
                    return self.reply(SUCCESS)
                self.send_error(404)

        return Handler
