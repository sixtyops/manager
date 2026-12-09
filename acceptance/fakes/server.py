"""Serve fake HTTPS devices with shared TLS and a fixed connection limit."""

import hashlib
import http.server
import selectors
import socket
import socketserver
import ssl
import subprocess
import tempfile
import threading
import time
from concurrent.futures import ThreadPoolExecutor, wait
from contextlib import ExitStack, contextmanager, suppress
from ipaddress import ip_address
from pathlib import Path

PORT = 443
MAX_CONNECTIONS = 8
CONNECTION_TIMEOUT = 2
SELECT_TIMEOUT = 0.05
STOP_TIMEOUT = 3


class _Listener(socketserver.TCPServer):
    allow_reuse_address = True
    request_queue_size = MAX_CONNECTIONS


class _IPv6Listener(_Listener):
    address_family = socket.AF_INET6


def _tls_context() -> tuple[ssl.SSLContext, str]:
    context = ssl.SSLContext(ssl.PROTOCOL_TLS_SERVER)
    with tempfile.TemporaryDirectory(prefix="manager-fake-tls-") as directory:
        cert = Path(directory) / "device.crt"
        key = Path(directory) / "device.key"
        subprocess.run([
            "openssl", "req", "-x509", "-newkey", "rsa:2048", "-nodes",
            "-keyout", str(key), "-out", str(cert), "-days", "1",
            "-subj", "/CN=localhost", "-addext", "basicConstraints=critical,CA:FALSE",
        ], check=True, timeout=10, stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
        context.load_cert_chain(cert, key)
        fingerprint = hashlib.sha256(ssl.PEM_cert_to_DER_cert(cert.read_text())).hexdigest()
    return context, fingerprint


def _disconnect(connection):
    with suppress(OSError):
        # Interrupt the transport while the worker still owns the TLS state.
        socket.socket.shutdown(connection, socket.SHUT_RDWR)


def _handle(server, connection, address):
    with connection, suppress(OSError):
        connection.do_handshake()
        server.finish_request(connection, address)


def _serve(selector, context, stopping, workers, connection_timeout):
    active = {}
    try:
        while not stopping.is_set():
            for future, (connection, deadline) in list(active.items()):
                if future.done():
                    del active[future]
                    future.result()
                elif time.monotonic() >= deadline:
                    _disconnect(connection)

            if len(active) >= MAX_CONNECTIONS:
                stopping.wait(SELECT_TIMEOUT)
                continue
            for key, _ in selector.select(SELECT_TIMEOUT):
                if stopping.is_set() or len(active) >= MAX_CONNECTIONS:
                    break
                server = key.data
                try:
                    connection, address = server.get_request()
                except (BlockingIOError, ConnectionAbortedError):
                    continue
                with connection:
                    client = context.wrap_socket(
                        connection, server_side=True, do_handshake_on_connect=False,
                    )
                try:
                    client.settimeout(connection_timeout)
                    future = workers.submit(_handle, server, client, address)
                except BaseException:
                    client.close()
                    raise
                active[future] = client, time.monotonic() + connection_timeout
    finally:
        for client, _ in active.values():
            _disconnect(client)
        _, pending = wait(active, timeout=STOP_TIMEOUT)
        if pending:
            raise RuntimeError("Fake device connections did not stop before the deadline.")
        for future in active:
            future.result()


@contextmanager
def serve_fake_devices(handlers: dict[str, type[http.server.BaseHTTPRequestHandler]],
                       *, connection_timeout=CONNECTION_TIMEOUT):
    context, fingerprint = _tls_context()
    stopping = threading.Event()
    errors = []

    with ExitStack() as stack:
        selector = stack.enter_context(selectors.DefaultSelector())
        for ip, handler in handlers.items():
            address = ip_address(ip)
            if not address.is_loopback:
                raise ValueError(f"Fake devices require a loopback address: {ip}")
            listener = _IPv6Listener if address.version == 6 else _Listener
            server = stack.enter_context(listener((ip, PORT), handler))
            server.socket.setblocking(False)
            selector.register(server, selectors.EVENT_READ, server)

        workers = ThreadPoolExecutor(max_workers=MAX_CONNECTIONS)
        stack.callback(workers.shutdown, wait=False)

        def run():
            try:
                _serve(selector, context, stopping, workers, connection_timeout)
            except Exception as error:
                errors.append(error)

        thread = threading.Thread(target=run, name="fake-device-listeners", daemon=True)
        thread.start()
        try:
            yield fingerprint
        finally:
            stopping.set()
            thread.join(timeout=STOP_TIMEOUT + SELECT_TIMEOUT + 1)
            if thread.is_alive():
                raise RuntimeError("The fake device server did not stop before the deadline.")
            if errors:
                raise errors[0]
