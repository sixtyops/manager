"""Check vendor reads against local HTTPS devices."""

import hashlib
import json
import os
import secrets
import shlex
import sqlite3
import ssl
import subprocess
import threading
import time
from contextlib import closing, contextmanager, suppress
from dataclasses import dataclass, field
from http.server import ThreadingHTTPServer
from pathlib import Path
from tempfile import TemporaryDirectory

import pytest

from .auth import complete_setup, login
from .fakes.epmp import LUCI as EPMP_LUCI, FakeEPMP
from .fakes.tachyon import FakeTachyon
from .fakes.wave import API as WAVE_API, FakeWave
from .test_inventory import verify_inventory_recovery

ROOT = Path(__file__).resolve().parents[1]
IP = "127.0.0.1"
SYSTEM = "/cgi.lua/status?type=system"
WIRELESS = "/cgi.lua/status?type=wireless,zones"
CONFIG = "/cgi.lua/config"
REGISTERED = {"model": "TNA-301", "role": "ap"}
OBSERVED = REGISTERED | {"serial": "<SERIAL_AP>", "firmware": "1.0.0"}


@dataclass
class Traffic:
    logins: int = 0
    reads: list = field(default_factory=list)
    unexpected: list = field(default_factory=list)


def _reader_command():
    command = os.environ.get("ACCEPTANCE_READER_COMMAND")
    if command is not None:
        return shlex.split(command)
    subprocess.run(
        ["cargo", "build", "--locked", "--example", "tachyon_read_probe"],
        cwd=ROOT / "rust", check=True, timeout=300, capture_output=True,
    )
    target = Path(os.environ.get("CARGO_TARGET_DIR", "target"))
    return [str(ROOT / "rust" / target / "debug" / "examples" / "tachyon_read_probe")]


@pytest.fixture
def read_tachyon():
    command = _reader_command()

    def read(payload):
        result = subprocess.run(
            command, text=True, capture_output=True, check=True, timeout=5,
            input=json.dumps(payload),
        )
        if payload["password"] in result.stdout + result.stderr:
            pytest.fail("Reader printed the fake password", pytrace=False)
        return json.loads(result.stdout)

    return read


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


def _fault_handler(fault, traffic, credentials, firmware, read_delay, disconnect_on):
    class Handler(FakeTachyon(IP, firmware=firmware).handler()):
        def do_POST(self):
            payload = self.rfile.read(int(self.headers.get("Content-Length", 0)))
            if self.path != "/cgi.lua/login" or json.loads(payload) != credentials:
                traffic.unexpected.append("unexpected login")
                self.send_error(403)
                return
            traffic.logins += 1
            self.reply(b"{}", cookie=f"token=session-{traffic.logins}; Path=/")

        def do_GET(self):
            if self.path not in (SYSTEM, WIRELESS, CONFIG):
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
            elif self.path == CONFIG and fault == "config_expiry" and traffic.logins == 1:
                self.send_error(401)
            elif self.path == CONFIG and fault == "config_oversized":
                self.send_response(200)
                self.send_header("Content-Length", str(256 * 1024 + 1))
                self.end_headers()
            elif self.path == disconnect_on or (fault == "retry" and len(traffic.reads) == 1):
                self.close_connection = True
            elif fault == "retry_clean_close" and len(traffic.reads) == 1:
                self.close_connection = True
                with suppress(OSError):
                    self.connection.unwrap()
            elif fault == "unavailable":
                self.send_error(503)
            elif fault == "timeout":
                time.sleep(0.6)
            elif fault == "redirect":
                self.send_response(307)
                self.send_header("Location", "/unexpected")
                self.end_headers()
            elif fault == "html":
                self.reply(b"<!doctype html><title>Login</title>")
            elif fault == "invalid_json":
                self.reply(b'{"system":')
            elif fault == "malformed_http":
                self.wfile.write(b"HTTP/1.1 XYZ Invalid\r\n\r\n")
                self.close_connection = True
            elif fault == "oversized":
                self.send_response(200)
                self.end_headers()
                self.wfile.write(b" " * (256 * 1024 + 1))
            else:
                if read_delay:
                    time.sleep(read_delay)
                with suppress(ConnectionError, ssl.SSLEOFError):
                    self.reply_status()

        def reply_status(self):
            if self.path == WIRELESS:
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
def _device(context, handler, *, port=0):
    class DeviceServer(ThreadingHTTPServer):
        daemon_threads = False

        def get_request(self):
            connection, address = super().get_request()
            connection.settimeout(3)
            if context is not None:
                connection = context.wrap_socket(
                    connection, server_side=True, do_handshake_on_connect=False,
                )
            return connection, address

        def finish_request(self, connection, address):
            if context is not None:
                try:
                    connection.do_handshake()
                except OSError:
                    return
            super().finish_request(connection, address)

    with DeviceServer((IP, port), handler) as server:
        thread = threading.Thread(target=server.serve_forever, kwargs={"poll_interval": 0.02})
        thread.start()
        try:
            yield f"{IP}:{server.server_port}"
        finally:
            server.shutdown()
            thread.join()


@pytest.fixture
def device_tls():
    with TemporaryDirectory(prefix="tachyon-reader-") as directory:
        context, pin = _device_tls(Path(directory) / "valid", ca="FALSE")
        invalid_context, invalid_pin = _device_tls(Path(directory) / "invalid", ca="TRUE")
    return context, pin, invalid_context, invalid_pin


@pytest.mark.skipif(os.environ.get("ACCEPTANCE_TARGET") != "rust", reason="Requires the Rust reader")
def test_tachyon_poll_faults(read_tachyon, device_tls):
    context, pin, invalid_context, invalid_pin = device_tls
    credentials = {"username": "fake-user", "password": secrets.token_hex(16)}
    verified = REGISTERED | {"verified_serial": OBSERVED["serial"]}

    def poll(
        fault=None, *, approved_pin=pin, tls=context, expected=verified,
        firmware=OBSERVED["firmware"], read_delay=0, budget=1500, disconnect_on=None,
        config_export=False, mode=None,
    ):
        traffic = Traffic()
        handler = _fault_handler(fault, traffic, credentials, firmware, read_delay, disconnect_on)
        if mode is not None:
            key = ("/cgi.lua/status", "wireless,zones")
            body = json.loads(handler.replies[key])
            body["wireless"]["vaps"][0]["operationMode"] = mode
            handler.replies[key] = json.dumps(body).encode()
        with _device(tls, handler) as address:
            result = read_tachyon({
                "address": address, "approved_pin": approved_pin, "expected": expected,
                "budget_ms": budget, **credentials,
                **({"config_export": True} if config_export else {}),
            })
        assert not traffic.unexpected
        return result, traffic

    result, _ = poll(expected=REGISTERED)
    assert result.get("identity") == OBSERVED
    result, _ = poll(mode="MaStEr")
    assert result.get("identity") == OBSERVED
    verified_from_first_poll = REGISTERED | {"verified_serial": result["identity"]["serial"]}
    result, _ = poll(expected=verified_from_first_poll, firmware="1.1.0")
    assert result.get("identity") == OBSERVED | {"firmware": "1.1.0"}

    for fault, reads, logins in (
        (None, [SYSTEM, WIRELESS], 1),
        ("retry", [SYSTEM, SYSTEM, WIRELESS], 1),
        ("retry_clean_close", [SYSTEM, SYSTEM, WIRELESS], 1),
        ("expiry", [SYSTEM, WIRELESS, SYSTEM, WIRELESS], 2),
        ("json_expiry", [SYSTEM, SYSTEM, WIRELESS], 2),
    ):
        result, traffic = poll(fault)
        assert result.get("identity") == OBSERVED, (fault, result)
        assert result["observed_at"].endswith("Z")
        assert traffic.logins == logins and traffic.reads == reads, fault

    for failed_read, preceding_reads in ((SYSTEM, []), (WIRELESS, [SYSTEM])):
        result, traffic = poll(disconnect_on=failed_read, budget=15000)
        assert result == {"error": "transport"}, failed_read
        assert traffic.logins == 1 and traffic.reads == preceding_reads + [failed_read] * 3

    for fault in ("html", "invalid_json", "malformed_http", "unavailable"):
        result, traffic = poll(fault)
        assert result == {"error": "invalid_response"}, fault
        assert traffic.logins == 1 and traffic.reads == [SYSTEM], fault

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
        ("redirect", "redirect", 1),
        ("oversized", "response_too_large", 1),
        ("role_mismatch", "identity_mismatch", 1),
    ):
        result, traffic = poll(fault, budget=350 if error == "deadline" else 1500)
        assert result == {"error": error}, fault
        assert traffic.logins == logins, fault

    # Each 1.1-second reply leaves 600 ms for TLS and scheduling on its own.
    result, traffic = poll(read_delay=1.1, budget=1700)
    assert result == {"error": "deadline"}
    assert traffic.logins == 1 and traffic.reads == [SYSTEM, WIRELESS]
    result, traffic = poll(read_delay=1.1, budget=3500)
    assert result.get("identity") == OBSERVED
    assert traffic.logins == 1 and traffic.reads == [SYSTEM, WIRELESS]

    for key, wrong in (("model", "TNA-302"), ("verified_serial", "wrong")):
        result, _ = poll(expected=verified | {key: wrong})
        assert result == {"error": "identity_mismatch"}, key

    result, traffic = poll(config_export=True)
    assert result == {"config_read": True}
    assert traffic.logins == 1 and traffic.reads == [SYSTEM, WIRELESS, CONFIG]

    result, traffic = poll("config_expiry", config_export=True, budget=4000)
    assert result == {"config_read": True}
    assert traffic.logins == 2 and traffic.reads == [SYSTEM, WIRELESS, CONFIG] * 2

    result, traffic = poll("config_oversized", config_export=True)
    assert result == {"error": "response_too_large"}
    assert traffic.reads == [SYSTEM, WIRELESS, CONFIG]

    result, traffic = poll(config_export=True, expected=REGISTERED)
    assert result == {"error": "identity_mismatch"}
    assert traffic.logins == 0 and not traffic.reads


def _wait_for_poll(read, ready):
    deadline = time.monotonic() + 10
    result = read()
    while not ready(result) and time.monotonic() < deadline:
        time.sleep(0.05)
        result = read()
    assert ready(result), result
    return result


@pytest.mark.skipif(os.environ.get("ACCEPTANCE_TARGET") != "rust", reason="Requires the Rust poller")
@pytest.mark.parametrize("role, model", [("ap", "Wave-AP"), ("cpe", "Wave-Nano")], ids=["ap", "cpe"])
def test_wave_poll(target, admin_password, tmp_path, role, model):
    wave = FakeWave(IP, poll_role=role)
    requests = []

    class Handler(wave.handler()):
        def dispatch(self):
            requests.append((self.command, self.path))
            super().dispatch()

        do_GET = do_POST = do_PUT = dispatch

    _check_vendor_poll(
        target, admin_password, tmp_path, Handler, requests,
        "Ubiquiti", role, model, wave.serial, wave.firmware,
    )
    assert requests == [
        ("GET", f"{WAVE_API}/public/device"),
        ("POST", f"{WAVE_API}/user/login"),
        ("GET", f"{WAVE_API}/device"),
        ("GET", f"{WAVE_API}/system/airos/configuration"),
        ("POST", f"{WAVE_API}/user/logout"),
    ]


@pytest.mark.skipif(os.environ.get("ACCEPTANCE_TARGET") != "rust", reason="Requires the Rust poller")
@pytest.mark.parametrize("role, model", [("ap", "ePMP 4600"), ("cpe", "ePMP 4616")], ids=["ap", "cpe"])
def test_epmp_poll(target, admin_password, role, model):
    radio = FakeEPMP(IP, role={"ap": "AP", "cpe": "SM"}[role], serial="epmp-fixture")
    requests = []

    class Handler(radio.handler()):
        def do_GET(self):
            requests.append((self.command, self.path))
            super().do_GET()

        def dispatch(self, form, image):
            endpoint = "login" if self.path == EPMP_LUCI else self.path.rpartition("/admin/")[2]
            requests.append((self.command, endpoint))
            if endpoint == "get_param":
                assert form == {"act": "config_regular", "debug": "true"}
            return super().dispatch(form, image)

    _check_vendor_poll(target, admin_password, Handler, requests, "Cambium", role, model,
                       radio.serial, radio.running)
    assert requests == [
        ("GET", "/js/cambium_sku.js"),
        ("POST", "login"),
        ("POST", "get_param"),
        ("POST", "logout"),
    ]
    assert radio.expires is None


def _check_vendor_poll(
    target, admin_password, handler, requests, vendor, role, model, serial, firmware
):
    with TemporaryDirectory() as tls_dir:
        tls, fingerprint = _device_tls(Path(tls_dir), ca="FALSE")
    _check_epmp_poll_with_tls(target, admin_password, tls, fingerprint, handler,
                              requests, vendor, role, model, serial, firmware)


def _check_epmp_poll_with_tls(
    target, admin_password, tls, fingerprint, handler, requests, vendor, role, model,
    serial, firmware
):
    pin = bytes(fingerprint)
    with (_device(tls, handler, port=443), target.start(fake_device_ips=(IP,)) as manager,
          manager.client() as client, closing(sqlite3.connect(manager.db_path)) as db):
        complete_setup(client, admin_password)
        login(client, "admin", admin_password)
        verify_inventory_recovery(client)
        site = client.post("/api/sites", json={"name": "Vendor poll site"})
        assert site.status_code == 200
        fields = {
            "site_id": site.json()["id"], "vendor": vendor,
            "username": "admin", "password": "fake",
        }
        if role == "cpe":
            parent = client.post("/api/devices", json={
                **fields, "ip": "192.0.2.1", "model": "Unsupported parent", "role": "ap",
            })
            assert parent.status_code == 200
            fields["parent_device_id"] = parent.json()["id"]
        registered = client.post("/api/devices", json={**fields, "ip": IP, "role": role, "model": model})
        assert registered.status_code == 200
        device_id = registered.json()["id"]

        # Pin approval uses the public contract added in https://github.com/sixtyops/manager/issues/1144.
        def observation():
            return db.execute(
                "SELECT pending_fingerprint, last_error, verified_serial, firmware_version "
                "FROM devices WHERE id = ?", (device_id,),
            ).fetchone()

        assert _wait_for_poll(observation, lambda row: row[0] is not None) == (
            pin, "trust_pending", None, None,
        )
        assert not requests
        with db:
            assert db.execute(
                "UPDATE devices SET pinned_fingerprint = pending_fingerprint, "
                "pending_fingerprint = NULL, pin_approved_by = 'admin', pin_approved_at = unixepoch(), "
                "poll_revision = poll_revision + 1, next_poll_at = 0 "
                "WHERE id = ? AND pending_fingerprint = ?", (device_id, pin),
            ).rowcount == 1

        key = {"ap": "aps", "cpe": "cpes"}[role]

        def status():
            response = client.get(f"/api/{key}")
            assert response.status_code == 200
            return next(row for row in response.json()[key] if row["id"] == device_id)

        online = _wait_for_poll(status, lambda row: row["status"] == "online")
        assert online["last_seen_at"] > 0
        assert online["vendor"].casefold() == vendor.casefold()
        assert online["model"] == model
        assert observation() == (None, None, serial, firmware)
