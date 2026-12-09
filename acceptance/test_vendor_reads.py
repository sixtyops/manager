"""Run the read-only Tachyon probe against a local device over HTTPS."""

import hashlib
import json
import os
import secrets
import ssl
import subprocess
import threading
import time
from contextlib import contextmanager
from dataclasses import dataclass, field
from http.server import ThreadingHTTPServer
from pathlib import Path

import pytest

from .fakes.tachyon import FakeTachyon

ROOT = Path(__file__).resolve().parents[1]
IP = "127.0.0.1"
SYSTEM = "/cgi.lua/status?type=system"
WIRELESS = "/cgi.lua/status?type=wireless,zones"
EXPECTED = {"model": "TNA-301", "serial": "<SERIAL_AP>", "role": "ap", "firmware": "1.0.0"}


@dataclass
class Traffic:
    logins: int = 0
    reads: list = field(default_factory=list)
    unexpected: list = field(default_factory=list)


@pytest.fixture
def read_probe():
    subprocess.run(
        ["cargo", "build", "--locked", "--example", "tachyon_read_probe"],
        cwd=ROOT / "rust", check=True, timeout=300, capture_output=True,
    )
    target = Path(os.environ.get("CARGO_TARGET_DIR", "target"))
    return ROOT / "rust" / target / "debug" / "examples" / "tachyon_read_probe"


def _device_tls(directory, *, ca):
    directory.mkdir()
    cert, key = (directory / name for name in ("device.crt", "device.key"))
    subprocess.run(
        ["openssl", "req", "-x509", "-newkey", "rsa:2048", "-nodes", "-days", "1",
         "-subj", "/CN=Fake Tachyon", "-addext", f"basicConstraints=critical,CA:{ca}",
         "-keyout", str(key), "-out", str(cert)],
        check=True, timeout=10, capture_output=True,
    )
    context = ssl.SSLContext(ssl.PROTOCOL_TLS_SERVER)
    context.load_cert_chain(cert, key)
    return context, list(hashlib.sha256(ssl.PEM_cert_to_DER_cert(cert.read_text())).digest())


def _fault_handler(fault, traffic, credentials):
    class Handler(FakeTachyon(IP).handler()):
        def do_POST(self):
            payload = self.rfile.read(int(self.headers.get("Content-Length", 0)))
            if self.path != "/cgi.lua/login" or json.loads(payload) != credentials:
                traffic.unexpected.append("unexpected login")
                self.send_error(403)
                return
            traffic.logins += 1
            self.reply(b"{}", cookie=f"token=session-{traffic.logins}; Path=/")

        def do_GET(self):
            if self.path not in (SYSTEM, WIRELESS):
                traffic.unexpected.append(self.path)
                self.send_error(404)
                return
            if self.headers.get("Cookie") != f"token=session-{traffic.logins}" or not traffic.logins:
                traffic.unexpected.append("missing current token")
                self.send_error(401)
                return
            traffic.reads.append(self.path)
            if fault == "repeated_expiry" or (fault == "expiry" and len(traffic.reads) == 2):
                self.send_error(401)
            elif fault == "json_expiry" and len(traffic.reads) == 1:
                self.reply(b'{"statusCode":401}')
            elif fault == "retry" and len(traffic.reads) == 1:
                self.send_error(503)
            elif fault == "timeout":
                time.sleep(0.6)
            elif fault == "shared_deadline" and self.path == SYSTEM:
                time.sleep(0.22)
                super().do_GET()
            elif fault == "shared_deadline":
                time.sleep(0.22)
            elif fault == "redirect":
                self.send_response(307)
                self.send_header("Location", "/unexpected")
                self.end_headers()
            elif fault == "html":
                self.reply(b"<!doctype html><title>Login</title>")
            elif fault == "invalid_json":
                self.reply(b'{"system":')
            elif fault == "oversized":
                self.send_response(200)
                self.end_headers()
                self.wfile.write(b" " * (256 * 1024 + 1))
            elif self.path == WIRELESS:
                mode = "sta" if fault == "role_mismatch" else "ap"
                body = json.loads(self.replies[("/cgi.lua/status", "wireless,zones")])
                body["wireless"]["vaps"][0]["operationMode"] = mode
                self.reply(json.dumps(body).encode())
            else:
                super().do_GET()

        def do_HEAD(self):
            traffic.unexpected.append(self.path)
            self.send_error(404)

    return Handler


@contextmanager
def _device(context, handler):
    with ThreadingHTTPServer((IP, 0), handler) as server:
        if context is not None:
            server.socket = context.wrap_socket(server.socket, server_side=True)
        thread = threading.Thread(target=server.serve_forever, kwargs={"poll_interval": 0.02})
        thread.start()
        try:
            yield f"{IP}:{server.server_port}"
        finally:
            server.shutdown()
            thread.join(timeout=1)


@pytest.mark.skipif(os.environ.get("ACCEPTANCE_TARGET") != "rust", reason="Requires the Rust reader")
def test_tachyon_poll_faults(read_probe, tmp_path):
    context, pin = _device_tls(tmp_path / "valid", ca="FALSE")
    invalid_context, invalid_pin = _device_tls(tmp_path / "invalid", ca="TRUE")
    credentials = {"username": "fake-user", "password": secrets.token_hex(16)}

    def poll(fault=None, *, approved_pin=pin, tls=context, expected=EXPECTED, budget=1500):
        traffic = Traffic()
        with _device(tls, _fault_handler(fault, traffic, credentials)) as address:
            result = subprocess.run(
                [str(read_probe)], text=True, capture_output=True, check=True, timeout=3,
                input=json.dumps({
                    "address": address, "approved_pin": approved_pin, "expected": expected,
                    "budget_ms": budget, **credentials,
                }),
            )
        assert credentials["password"] not in result.stdout + result.stderr
        assert not traffic.unexpected
        return json.loads(result.stdout), traffic

    for fault, reads, logins in (
        (None, [SYSTEM, WIRELESS], 1),
        ("retry", [SYSTEM, SYSTEM, WIRELESS], 1),
        ("expiry", [SYSTEM, WIRELESS, SYSTEM, WIRELESS], 2),
        ("json_expiry", [SYSTEM, SYSTEM, WIRELESS], 2),
    ):
        result, traffic = poll(fault)
        assert result.get("identity") == EXPECTED, (fault, result)
        assert result["observed_at"].endswith("Z")
        assert traffic.logins == logins and traffic.reads == reads, fault

    result, traffic = poll(approved_pin=None)
    assert result == {"pending_pin": pin}
    assert traffic.logins == 0 and not traffic.reads
    for options, error in (
        ({"approved_pin": [pin[0] ^ 1, *pin[1:]]}, "certificate_changed"),
        ({"tls": invalid_context, "approved_pin": invalid_pin}, "invalid_tls"),
    ):
        result, traffic = poll(**options)
        assert result == {"error": error}
        assert traffic.logins == 0 and not traffic.reads

    result, traffic = poll(tls=None)
    assert result.get("error") in {"transport", "invalid_tls"}
    assert traffic.logins == 0 and not traffic.reads

    for fault, error, logins in (
        ("repeated_expiry", "session_expired", 2),
        ("timeout", "deadline", 1),
        ("shared_deadline", "deadline", 1),
        ("redirect", "redirect", 1),
        ("html", "invalid_response", 1),
        ("invalid_json", "invalid_response", 1),
        ("oversized", "response_too_large", 1),
        ("role_mismatch", "identity_mismatch", 1),
    ):
        result, traffic = poll(fault, budget=350 if error == "deadline" else 1500)
        assert result == {"error": error}, fault
        assert traffic.logins == logins, fault
        if fault == "shared_deadline":
            assert traffic.reads == [SYSTEM, WIRELESS]

    for key, wrong in (("model", "TNA-302"), ("serial", "wrong"), ("firmware", "9.0.0")):
        result, _ = poll(expected=EXPECTED | {key: wrong})
        assert result == {"error": "identity_mismatch"}, key
