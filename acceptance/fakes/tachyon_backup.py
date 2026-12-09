"""Serve changing Tachyon configs and record attempted config writes."""

import json
from threading import Event
from urllib.parse import urlsplit

from .tachyon import FakeTachyon, _capture


class BackupTachyon:
    def __init__(self):
        self.ip = "127.0.0.1"
        self.config = _capture("management_zone_dhcp")
        self.config_status = 200
        self.reject_login = False
        self.writes = []
        self.dry_run_started = Event()
        self.release_dry_run = Event()
        self.release_dry_run.set()

    def handler(self):
        backup = self
        base = FakeTachyon(self.ip).handler()

        class Handler(base):
            def do_GET(self):
                if self.path != "/cgi.lua/config":
                    return super().do_GET()
                if backup.config_status == 200:
                    self.reply(json.dumps(backup.config).encode())
                else:
                    self.send_error(backup.config_status)

            def do_POST(self):
                path = urlsplit(self.path)
                if path.path == "/cgi.lua/login" and backup.reject_login:
                    self.rfile.read(int(self.headers["Content-Length"]))
                    return self.reply(b'{"statusCode":401}')
                if path.path != "/cgi.lua/config":
                    return super().do_POST()
                self.rfile.read(int(self.headers["Content-Length"]))
                backup.writes.append(path.query)
                if path.query == "dry_run=true":
                    backup.dry_run_started.set()
                    backup.release_dry_run.wait(timeout=1.8)
                self.send_error(422)

        return Handler
