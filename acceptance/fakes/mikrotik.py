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
                    body = json.dumps(data[path]).encode()
                    self.send_response(200)
                    self.send_header("Content-Type", "application/json")
                    self.send_header("Content-Length", str(len(body)))
                    self.end_headers()
                    self.wfile.write(body)
                else:
                    self.send_error(404)

        return Handler
