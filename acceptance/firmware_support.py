"""Route test appliance HTTPS traffic to local firmware and clock fakes.

The 2.0.0 acceptance target must honor `https_proxy` for the time source
and the test device IPs. It must trust `SSL_CERT_FILE` for timeapi.io.
Device TLS keeps the Tachyon client's existing verification behavior.

When set, `ACCEPTANCE_CLOCK_FILE` contains one UTC timestamp in RFC 3339
format. Read it for application decisions that use wall time, including preview
and dispatch. The fake time source reads the same file. TLS certificate
validation uses real time. Keep deadlines on a monotonic clock. The Python
adapter can opt in to this clock for exact boundary tests.

When set, `ACCEPTANCE_FIRMWARE_SNAPSHOT_FILE` names a JSON input snapshot with
`sites` (ID to name) and `observations` (IP to record). Each observation has
role, model, site_id, version, seen, error, enabled and confirmed_version.
Load these records before the first start. Keep their firmware and poll
observations fixed during the test. Other devices poll and update normally.
An optional `legacy_rollout` record has `id`, `firmware_file`, `target_version`,
`status`, `pause_reason`, and `members`. Each member has `ip`,
`phase_assigned`, and `status`.
The Python seed loads it before startup. A fresh-install target may ignore it.

When set, `ACCEPTANCE_CONFIRMATION_FAULT_FILE` names a text file. Empty or
absent means normal reads. A value of `ap` or `switch` fails only that fleet
read for Firmware Hold confirmation. Inventory and pending-work reads still
succeed. Read the file at each confirmation fleet read.

Use public APIs to arrange state where available. If no API exists for the
initial state, edit the input snapshot before the first start. Pass the closed,
checkpointed snapshot for that target to `launch.start(seed_db=path)`.
Use the supplied `ACCEPTANCE_DB_PATH` and retain the seeded records at startup.
Restart with `launch.start()` to reuse the target's persisted state.
"""

import json
import re
import select
import socket
import sqlite3
import ssl
import subprocess
import sys
from contextlib import ExitStack, closing, contextmanager, suppress
from dataclasses import replace
from datetime import datetime, timezone
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from threading import Lock, Thread
from urllib.parse import parse_qs, urlsplit
from zoneinfo import ZoneInfo

from .target import REPO


class FirmwareClock:
    def __init__(self, target, start=None, *, freeze_python=False):
        self.path = None
        if start is not None and (target.name == "rust" or freeze_python):
            self.path = target.work_dir / "clock.txt"
            self._write(start)

    def now(self):
        if self.path is None:
            return datetime.now(timezone.utc)
        return datetime.fromisoformat(self.path.read_text())

    def advance(self, delta):
        assert self.path is not None, "Start the target with clock control before advancing time."
        self._write(self.now() + delta)

    def _write(self, utc):
        staged = self.path.with_suffix(".next")
        staged.write_text(utc.astimezone(timezone.utc).isoformat())
        staged.replace(self.path)


class BoundedServer(ThreadingHTTPServer):
    daemon_threads = False
    request_queue_size = 8

    def __init__(self, handler, tls=None):
        self.tls = tls
        self.connections = set()
        self.lock = Lock()
        super().__init__(("127.0.0.1", 0), handler)

    def get_request(self):
        connection, address = super().get_request()
        connection.settimeout(3)
        if self.tls:
            connection = self.tls.wrap_socket(
                connection, server_side=True, do_handshake_on_connect=False,
            )
        return connection, address

    def process_request(self, connection, address):
        with self.lock:
            if len(self.connections) >= self.request_queue_size:
                self.shutdown_request(connection)
                return
            self.connections.add(connection)
        super().process_request(connection, address)

    def process_request_thread(self, connection, address):
        try:
            super().process_request_thread(connection, address)
        finally:
            with self.lock:
                self.connections.remove(connection)

    def server_close(self):
        with self.lock:
            for connection in self.connections:
                with suppress(OSError):
                    socket.socket.shutdown(connection, socket.SHUT_RDWR)
        super().server_close()


@contextmanager
def serve_in_thread(server):
    with server:
        thread = Thread(target=server.serve_forever, kwargs={"poll_interval": 0.05})
        thread.start()
        try:
            yield server.server_address[1]
        finally:
            server.shutdown()
            thread.join()


@contextmanager
def trusted_time(work_dir, clock):
    ca_cert = work_dir / "clock-ca.crt"
    ca_key = work_dir / "clock-ca.key"
    cert = work_dir / "clock.crt"
    key = work_dir / "clock.key"
    csr = work_dir / "clock.csr"
    config = work_dir / "clock-openssl.cnf"
    config.write_text("""\
[req]
distinguished_name = dn
[dn]
[ca]
basicConstraints = critical, CA:TRUE
keyUsage = critical, keyCertSign
subjectKeyIdentifier = hash
[server]
basicConstraints = critical, CA:FALSE
keyUsage = critical, digitalSignature, keyEncipherment
extendedKeyUsage = serverAuth
subjectAltName = DNS:timeapi.io
authorityKeyIdentifier = keyid
""")
    commands = [
        [
            "openssl", "req", "-x509", "-newkey", "rsa:2048", "-nodes", "-days", "1",
            "-keyout", str(ca_key), "-out", str(ca_cert), "-subj", "/CN=Acceptance Clock CA",
            "-config", str(config), "-extensions", "ca",
        ],
        [
            "openssl", "req", "-new", "-newkey", "rsa:2048", "-nodes",
            "-keyout", str(key), "-out", str(csr), "-subj", "/CN=timeapi.io",
            "-config", str(config),
        ],
        [
            "openssl", "x509", "-req", "-in", str(csr), "-CA", str(ca_cert),
            "-CAkey", str(ca_key), "-set_serial", "1", "-days", "1", "-out", str(cert),
            "-extfile", str(config), "-extensions", "server",
        ],
    ]
    for command in commands:
        subprocess.run(
            command, check=True, timeout=10, stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL,
        )
    context = ssl.SSLContext(ssl.PROTOCOL_TLS_SERVER)
    context.load_cert_chain(cert, key)

    class Clock(BaseHTTPRequestHandler):
        def log_message(self, *_args):
            pass

        def do_GET(self):
            query = parse_qs(urlsplit(self.path).query)
            zone = ZoneInfo(query["timeZone"][0])
            now = clock.now().astimezone(zone)
            data = json.dumps({"dateTime": now.isoformat()}).encode()
            self.send_response(200)
            self.send_header("Content-Length", str(len(data)))
            self.end_headers()
            self.wfile.write(data)

    with serve_in_thread(BoundedServer(Clock, tls=context)) as port:
        yield port, ca_cert, context


@contextmanager
def offline_firmware_target(
    target, device_ips, *, clock=None, device_handlers=None, snapshot=None, confirmation_fault=None,
):
    if clock is None:
        clock = FirmwareClock(target)
    with ExitStack() as stack:
        clock_port, ca_cert, tls = stack.enter_context(trusted_time(target.work_dir, clock))
        device_routes = {ip: (loopback_address(ip), 443) for ip in device_ips}
        for ip, handler in (device_handlers or {}).items():
            port = stack.enter_context(serve_in_thread(BoundedServer(handler, tls=tls)))
            device_routes[ip] = "127.0.0.1", port
        routes = {"timeapi.io:443": ("127.0.0.1", clock_port)}
        routes.update({
            f"{ip}:443": address for ip, address in device_routes.items()
        })

        class Proxy(BaseHTTPRequestHandler):
            def log_message(self, *_args):
                pass

            def do_CONNECT(self):
                address = routes.get(self.path)
                if address is None:
                    self.send_error(403)
                    return
                with suppress(OSError), socket.create_connection(address, timeout=2) as backend:
                    self.send_response_only(200)
                    self.end_headers()
                    channels = {self.connection: backend, backend: self.connection}
                    while readable := select.select(list(channels), [], [], 3)[0]:
                        for source in readable:
                            data = source.recv(65536)
                            if not data:
                                return
                            channels[source].sendall(data)

        with serve_in_thread(BoundedServer(Proxy)) as port:
            command = [
                "env", f"https_proxy=http://127.0.0.1:{port}", f"SSL_CERT_FILE={ca_cert}",
            ]
            if clock.path is not None:
                command.append(f"ACCEPTANCE_CLOCK_FILE={clock.path}")
            if snapshot is not None:
                command.append(f"ACCEPTANCE_FIRMWARE_SNAPSHOT_FILE={snapshot}")
            if confirmation_fault is not None:
                command.append(f"ACCEPTANCE_CONFIRMATION_FAULT_FILE={confirmation_fault}")
            if target.name == "python" and (clock.path or confirmation_fault):
                adapter = target.work_dir / "sitecustomize.py"
                adapter.write_text(PYTHON_STARTUP)
                command.append(f"PYTHONPATH={adapter.parent}")
            command.extend(target.start_command or [
                sys.executable, "-m", "uvicorn", "updater.app:app",
                "--host", "{host}", "--port", "{port}",
            ])
            yield replace(target, start_command=command)


def loopback_address(ip):
    return f"127.0.0.{ip.rsplit('.', 1)[1]}"


def firmware_snapshot(target, *, sites, observations, legacy_rollout=None):
    """Return the logical snapshot and the optional Python seed database."""
    snapshot = target.work_dir / "firmware-snapshot.json"
    data = {"sites": sites, "observations": observations}
    if legacy_rollout is not None:
        data["legacy_rollout"] = legacy_rollout
    snapshot.write_text(json.dumps(data))
    if target.name != "python":
        return snapshot, None

    # Read only the table definitions. Startup creates the remaining schema.
    base_schema = (REPO / "updater/db/schema.py").read_text()
    seed = target.work_dir / "firmware-seed.db"
    with closing(sqlite3.connect(seed)) as db, db:
        for table in ("tower_sites", "devices", "firmware_confirmations"):
            db.execute(re.search(rf"CREATE TABLE IF NOT EXISTS {table} \([^;]+;", base_schema)[0])
        db.executemany("INSERT INTO tower_sites(id, name) VALUES (?, ?)", sites.items())
        for ip, record in observations.items():
            db.execute(
                "INSERT INTO devices(ip, role, model, tower_site_id, firmware_version, "
                "last_seen, last_error, enabled, username, password) "
                "VALUES (?, ?, ?, ?, ?, ?, ?, ?, 'fake', '')",
                (ip, record["role"], record["model"], record["site_id"], record["version"],
                 record["seen"], record["error"], record["enabled"]),
            )
            if record["confirmed_version"]:
                db.execute(
                    "INSERT INTO firmware_confirmations(ip, version, confirmed_at) "
                    "VALUES (?, ?, CURRENT_TIMESTAMP)",
                    (ip, record["confirmed_version"]),
                )
        db.execute("""
            CREATE TABLE acceptance_observations (ip TEXT PRIMARY KEY)
        """)
        db.executemany("INSERT INTO acceptance_observations VALUES (?)", ((ip,) for ip in observations))
        db.execute("""
            CREATE TRIGGER acceptance_keep_observations
            BEFORE UPDATE OF last_seen, last_error, firmware_version ON devices
            WHEN OLD.ip IN (SELECT ip FROM acceptance_observations)
            BEGIN SELECT RAISE(IGNORE); END
        """)
        if legacy_rollout is not None:
            for table in ("rollouts", "rollout_devices"):
                db.execute(re.search(rf"CREATE TABLE IF NOT EXISTS {table} \([^;]+;", base_schema)[0])
            db.execute(
                "INSERT INTO rollouts (id, firmware_file, target_version, status, pause_reason) "
                "VALUES (:id, :firmware_file, :target_version, :status, :pause_reason)",
                legacy_rollout,
            )
            db.executemany(
                "INSERT INTO rollout_devices (rollout_id, ip, phase_assigned, status) "
                "VALUES (:rollout_id, :ip, :phase_assigned, :status)",
                ({"rollout_id": legacy_rollout["id"], **row} for row in legacy_rollout["members"]),
            )
    return snapshot, seed


# Python has no launch options for these inputs. Adapt its standard library
# boundary in the child process. The test client only uses public APIs.
PYTHON_STARTUP = """
import datetime
import os
import sqlite3
import sys
from pathlib import Path

if clock_file := os.environ.get("ACCEPTANCE_CLOCK_FILE"):
    class AcceptanceDateTime(datetime.datetime):
        @classmethod
        def now(cls, tz=None):
            utc = cls.fromisoformat(Path(clock_file).read_text())
            if tz is None:
                return utc.astimezone().replace(tzinfo=None)
            return utc.astimezone(tz)

    datetime.datetime = AcceptanceDateTime

if fault_file := os.environ.get("ACCEPTANCE_CONFIRMATION_FAULT_FILE"):
    fault_path = Path(fault_file)
    connect = sqlite3.connect

    class AcceptanceConnection(sqlite3.Connection):
        def execute(self, sql, parameters=()):
            caller = sys._getframe(1)
            if (caller.f_code.co_name == "get_devices_dict"
                    and caller.f_back.f_back.f_code.co_name == "_confirmed_family_devices"
                    and fault_path.exists()
                    and caller.f_locals["role"] == fault_path.read_text().strip()):
                raise sqlite3.OperationalError("Acceptance confirmation fleet read is unavailable")
            return super().execute(sql, parameters)

    def acceptance_connect(*args, **kwargs):
        return connect(*args, **{"factory": AcceptanceConnection, **kwargs})

    sqlite3.connect = acceptance_connect
"""
