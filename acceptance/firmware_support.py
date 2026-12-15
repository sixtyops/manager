"""Route test appliance HTTPS traffic to local firmware and clock fakes.

The 2.0.0 acceptance target must honor `https_proxy` for the time source
and the test device IPs. It must trust `SSL_CERT_FILE` for timeapi.io.
Device TLS keeps the Tachyon client's existing verification behavior.

When set, `ACCEPTANCE_CLOCK_FILE` contains one UTC timestamp in RFC 3339
format. Read it for application decisions that use wall time, including preview
and dispatch. The fake time source reads the same file. TLS certificate
validation uses real time. Keep deadlines on a monotonic clock.

When set, `ACCEPTANCE_FIRMWARE_SNAPSHOT_FILE` names a JSON input snapshot with
`sites` (ID to name) and `observations` (IP to record). Each observation has
role, model, site_id, version, seen, error, enabled and confirmed_version.
Load these records before the first start. Keep their firmware and poll
observations fixed during the test. Other devices poll and update normally.
An optional `legacy_rollout` record has `id`, `firmware_file`, `target_version`,
`status`, `pause_reason`, and `members`. Each member has `ip`,
`phase_assigned`, and `status`.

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
import select
import socket
import ssl
import subprocess
from contextlib import ExitStack, contextmanager, suppress
from dataclasses import replace
from datetime import datetime, timezone
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from threading import Lock, Thread
from urllib.parse import parse_qs, urlsplit
from zoneinfo import ZoneInfo



class FirmwareClock:
    def __init__(self, target, start=None):
        self.path = None
        if start is not None:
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
            command.extend(target.start_command)
            yield replace(target, start_command=command)


def loopback_address(ip):
    return f"127.0.0.{ip.rsplit('.', 1)[1]}"


def firmware_snapshot(target, *, sites, observations, legacy_rollout=None):
    """Return the logical snapshot and an empty database seed."""
    snapshot = target.work_dir / "firmware-snapshot.json"
    data = {"sites": sites, "observations": observations}
    if legacy_rollout is not None:
        data["legacy_rollout"] = legacy_rollout
    snapshot.write_text(json.dumps(data))
    return snapshot, None
