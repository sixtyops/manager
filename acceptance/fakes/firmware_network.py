"""Route test appliance HTTPS traffic to local firmware and clock fakes."""

import json
import select
import socket
import socketserver
import ssl
import subprocess
import sys
from contextlib import contextmanager, suppress
from dataclasses import replace
from datetime import datetime
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from threading import Thread
from urllib.parse import parse_qs, urlsplit
from zoneinfo import ZoneInfo


@contextmanager
def serve_in_thread(server):
    with server:
        thread = Thread(target=server.serve_forever, daemon=True)
        thread.start()
        try:
            yield server.server_address[1]
        finally:
            server.shutdown()
            thread.join()


@contextmanager
def trusted_time(work_dir):
    cert = work_dir / "clock.crt"
    key = work_dir / "clock.key"
    subprocess.run([
        "openssl", "req", "-x509", "-newkey", "rsa:2048", "-nodes", "-days", "1",
        "-keyout", str(key), "-out", str(cert), "-subj", "/CN=timeapi.io",
        "-addext", "subjectAltName=DNS:timeapi.io",
    ], check=True, timeout=10, stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
    context = ssl.SSLContext(ssl.PROTOCOL_TLS_SERVER)
    context.load_cert_chain(cert, key)

    class Clock(BaseHTTPRequestHandler):
        def log_message(self, *_args):
            pass

        def do_GET(self):
            query = parse_qs(urlsplit(self.path).query)
            now = datetime.now(ZoneInfo(query["timeZone"][0]))
            data = json.dumps({"dateTime": now.isoformat()}).encode()
            self.send_response(200)
            self.send_header("Content-Length", str(len(data)))
            self.end_headers()
            self.wfile.write(data)

    server = ThreadingHTTPServer(("127.0.0.1", 0), Clock)
    server.socket = context.wrap_socket(server.socket, server_side=True)
    with serve_in_thread(server) as port:
        yield port, cert


@contextmanager
def offline_firmware_target(target, device_ips):
    with trusted_time(target.work_dir) as (clock_port, cert):
        routes = {"timeapi.io:443": ("127.0.0.1", clock_port)}
        routes.update({
            f"{ip}:443": (loopback_address(ip), 443) for ip in device_ips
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

        class ProxyServer(socketserver.ThreadingMixIn, socketserver.TCPServer):
            daemon_threads = True

        with serve_in_thread(ProxyServer(("127.0.0.1", 0), Proxy)) as port:
            command = [
                "env", f"https_proxy=http://127.0.0.1:{port}", f"SSL_CERT_FILE={cert}",
                *(target.start_command or [
                    sys.executable, "-m", "uvicorn", "updater.app:app",
                    "--host", "{host}", "--port", "{port}",
                ]),
            ]
            yield replace(target, start_command=command)


def loopback_address(ip):
    return f"127.0.0.{ip.rsplit('.', 1)[1]}"
