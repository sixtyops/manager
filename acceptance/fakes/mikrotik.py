"""Read-only RouterOS REST fixture for the pinned discovery tests."""

import json
from http.server import BaseHTTPRequestHandler
from urllib.parse import urlsplit


class FakeMikroTik:
    def __init__(self, *, realm="RouterOS", reject=False):
        self.realm = realm
        self.reject = reject
        self.auth_paths = []

    def handler(self):
        fake = self
        data = {
            "/rest/system/resource": {
                "platform": "MikroTik",
                "board-name": "CHR",
                "version": "7.20 (stable)",
            },
            "/rest/snmp": {"enabled": "true", "location": "Lab West"},
            "/rest/ip/settings": {"ip-forward": "true"},
            "/rest/system/license": {"system-id": "Fixture01"},
            "/rest/interface/ethernet": [{"mac-address": "02:00:00:00:00:AA"}],
            "/rest/ip/neighbor": [
                {"address": "192.0.2.4", "mac-address": "02:00:00:00:01:11"}
            ],
        }

        class Handler(BaseHTTPRequestHandler):
            def log_message(self, *args):
                pass

            def do_GET(self):
                path = urlsplit(self.path).path
                authorized = self.headers.get("Authorization", "").startswith("Basic ")
                if authorized:
                    fake.auth_paths.append(path)
                if path == "/rest/system/identity" or (path in data and (not authorized or fake.reject)):
                    self.send_response(401)
                    self.send_header("WWW-Authenticate", f'Basic realm="{fake.realm}"')
                    self.end_headers()
                elif path in data:
                    projection = {
                        "/rest/snmp": ".proplist=enabled,location",
                        "/rest/ip/settings": ".proplist=ip-forward",
                    }.get(path)
                    if projection and urlsplit(self.path).query != projection:
                        return self.send_error(400)
                    body = json.dumps(data[path]).encode()
                    self.send_response(200)
                    self.send_header("Content-Type", "application/json")
                    self.send_header("Content-Length", str(len(body)))
                    self.end_headers()
                    self.wfile.write(body)
                else:
                    self.send_error(404)

        return Handler


if __name__ == "__main__":
    import ssl
    import sys
    from http.server import ThreadingHTTPServer
    from threading import Thread

    context = ssl.SSLContext(ssl.PROTOCOL_TLS_SERVER)
    context.load_cert_chain("tests/fixtures/tls_probe/probe_cert.pem", "tests/fixtures/tls_probe/probe_key.pem")
    fake = FakeMikroTik()
    with ThreadingHTTPServer(("127.0.0.1", 0), fake.handler()) as server:
        server.socket = context.wrap_socket(server.socket, server_side=True)
        Thread(target=server.serve_forever, daemon=True).start()
        print(server.server_port, flush=True)
        sys.stdin.read()
        if "--check-projection" in sys.argv:
            # Wrong serial, wrong v7 firmware and success. v6 never authenticates.
            assert fake.auth_paths.count("/rest/system/resource") == 3
            assert fake.auth_paths.count("/rest/snmp") == 1
            assert fake.auth_paths.count("/rest/ip/settings") == 1
