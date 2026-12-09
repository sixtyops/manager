"""Generate isolated Tachyon identities and seed Manager through its APIs."""

import base64
import hashlib
import json
import os
import secrets
import time
from datetime import datetime, timedelta, timezone
from ipaddress import IPv4Address
from threading import Event, Lock
from zoneinfo import ZoneInfo

from cryptography.fernet import Fernet

from acceptance.fakes import FakeTachyon

HEALTH_WORKERS = 4
FIRMWARE = "9.9.9"
ARTIFACT = f"TNA-30x-{FIRMWARE}.bin"


def json_response(response):
    assert response.status_code == 200, f"{response.request.url.path}: HTTP {response.status_code}"
    return response.json()


class Fleet:
    def __init__(self, size):
        self.ips = tuple(str(IPv4Address("127.1.0.1") + i) for i in range(size))
        self.ip_set = set(self.ips)
        self.sites = {ip: f"Load site {i // 100:03}" for i, ip in enumerate(self.ips)}
        self.active = {"health": 0, "config": 0}
        self.peak = self.active.copy()
        self.requests = self.active.copy()
        self.device_writes = 0
        self.lock = Lock()
        self.health_started = Event()

    def handlers(self):
        base = FakeTachyon(self.ips[0]).handler()
        fleet = self

        class MeasuredTachyon(base):
            def do_GET(self):
                kind = "config" if self.path == "/cgi.lua/config" else "health"
                if kind == "health":
                    fleet.health_started.set()
                with fleet.lock:
                    fleet.active[kind] += 1
                    fleet.requests[kind] += 1
                    fleet.peak[kind] = max(fleet.peak[kind], fleet.active[kind])
                try:
                    time.sleep(0.002)
                    super().do_GET()
                finally:
                    with fleet.lock:
                        fleet.active[kind] -= 1

            def do_POST(self):
                if self.path != "/cgi.lua/login":
                    with fleet.lock:
                        fleet.device_writes += 1
                super().do_POST()

        handlers = {}
        for index, ip in enumerate(self.ips):
            replies = base.replies.copy()
            key = ("/cgi.lua/status", "system")
            reply = json.loads(replies[key])
            reply["system"]["serial"] = f"LOAD-{index:06}"
            reply["system"]["general"] = {"location": self.sites[ip], "name": f"Load AP {index:05}"}
            replies[key] = json.dumps(reply).encode()
            handlers[ip] = type("LoadTachyon", (MeasuredTachyon,), {"replies": replies})
        return handlers

    def seed(self, client):
        upload = json_response(client.post("/api/upload-firmware", files={
            "file": (ARTIFACT, b"acceptance fixture for queue preview"),
        }))
        assert upload["filename"] == ARTIFACT
        now = datetime.now(timezone.utc)
        zone = "UTC" if now.hour < 23 else "Etc/GMT-12"
        if now.minute >= 40:
            zone = "Asia/Kathmandu"
        self.previous_backup = now - timedelta(hours=23, minutes=30)
        settings = json_response(client.put("/api/settings", json={
            "timezone": zone,
            "config_enforce_hour": now.astimezone(ZoneInfo(zone)).hour,
            "poller_concurrency": HEALTH_WORKERS,
            "schedule_enabled": "false",
            "selected_firmware_30x": ARTIFACT,
        }))
        assert settings["success"] is True

        salt = os.urandom(16)
        passphrase = secrets.token_urlsafe(24)
        key = hashlib.pbkdf2_hmac("sha256", passphrase.encode(), salt, 480_000)
        cipher = Fernet(base64.urlsafe_b64encode(key))
        encrypted = cipher.encrypt(b"fake-password").decode()
        csv = f"# salt={base64.b64encode(salt).decode()}\nip,username,password\n"
        csv += "".join(f"{ip},admin,{encrypted}\n" for ip in self.ips)
        prior = b'{"previous_config":true}'
        config = cipher.encrypt(prior).decode()
        self.previous_hash = hashlib.sha256(prior).hexdigest()
        backup_time = self.previous_backup.replace(tzinfo=None).isoformat()
        csv += "# section=device_configs\nip,fetched_at,config_hash,config_json,kind\n"
        csv += "".join(f"{ip},{backup_time},{self.previous_hash},{config},poll\n" for ip in self.ips)
        result = json_response(client.post("/api/backup/import", data={"passphrase": passphrase},
                                           files={"file": ("fleet.csv", csv)}, timeout=240))
        for section in ("devices", "device_configs"):
            imported = result[section]
            assert imported["added"] == len(self.ips)
            assert imported.get("updated", 0) == imported["failed"] == imported["skipped"] == 0
            assert imported["errors"] == []
