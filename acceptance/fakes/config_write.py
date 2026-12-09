"""Serve one fake configuration target on an unprivileged loopback port."""

import socket
from contextlib import contextmanager
from http.server import BaseHTTPRequestHandler, HTTPServer
from threading import Thread


class FakeConfigWrite:
    def __init__(self):
        self.write_fault = "accept_write_then_disconnect"
        self.read_fault = None
        self.events = []
        self.values = {}
        self.no_effect = set()

    def write(self, target, attempt, value):
        self.events.append(("write", target, attempt))
        if self.write_fault == "no_effect":
            self.no_effect.add((target, attempt))
        else:
            self.values[target] = value

    def read(self, target, attempt):
        self.events.append(("read", target, attempt))
        if self.read_fault == "failed":
            return 503, b""
        if self.read_fault == "unknown":
            return 200, b"unknown"
        if self.values.get(target) == b"192.0.2.13":
            return 200, b"desired"
        if (target, attempt) in self.no_effect:
            return 200, b"no_effect"
        return 200, b"unknown"

    @contextmanager
    def serve(self):
        fake = self

        class Handler(BaseHTTPRequestHandler):
            timeout = 2

            def log_message(self, *_args):
                pass

            def respond(self, status, body=b""):
                self.send_response(status)
                self.send_header("Content-Length", str(len(body)))
                self.end_headers()
                self.wfile.write(body)

            def do_POST(self):
                _, _, target, attempt = self.path.split("/")
                fake.write(int(target), int(attempt), self.rfile.read(int(self.headers["Content-Length"])))
                if fake.write_fault == "acknowledge":
                    self.respond(200)
                else:
                    self.connection.shutdown(socket.SHUT_RDWR)

            def do_GET(self):
                _, _, target, attempt = self.path.split("/")
                self.respond(*fake.read(int(target), int(attempt)))

        with HTTPServer(("127.0.0.1", 0), Handler) as server:
            thread = Thread(target=server.serve_forever, daemon=True)
            thread.start()
            try:
                yield f"127.0.0.1:{server.server_port}"
            finally:
                server.shutdown()
                thread.join()
