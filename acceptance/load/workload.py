"""Generate isolated Tachyon identities and seed Manager through its APIs."""

import base64
import hashlib
import json
import os
import secrets
import sqlite3
import time
from concurrent.futures import ThreadPoolExecutor
from datetime import datetime, timedelta, timezone
from http.cookies import SimpleCookie
from itertools import count
from ipaddress import IPv4Address
from threading import Event, Lock
from urllib.parse import parse_qs, urlsplit
from zoneinfo import ZoneInfo

from cryptography.fernet import Fernet

from acceptance.fakes import FakeTachyon

from .polls import Polls

HEALTH_WORKERS = 4
RUST_HEALTH_SLOTS = 32
FIRMWARE = "9.9.9"
ARTIFACT = f"TNA-30x-{FIRMWARE}.bin"


def json_response(response):
    assert response.status_code == 200, f"{response.request.url.path}: HTTP {response.status_code}"
    return response.json()


def all_aps(client):
    aps = []
    offset = 0
    while True:
        response = client.get(
            "/api/aps", params={"limit": 500, "offset": offset}, timeout=20
        )
        page = json_response(response)["aps"]
        aps.extend(page)
        if len(page) < 500:
            return aps
        offset += len(page)


class Fleet:
    def __init__(self, size):
        self.ips = tuple(str(IPv4Address("127.1.0.1") + i) for i in range(size))
        self.ip_set = set(self.ips)
        self.sites = {ip: f"Load site {i // 100:03}" for i, ip in enumerate(self.ips)}
        self.device_writes = 0
        self.lock = Lock()
        self.health_started = Event()
        self.polls = Polls()
        self.tokens = count()
        self.warmed = set()
        self.refresh_config = Event()

    def handlers(self):
        base = FakeTachyon(self.ips[0], firmware="1.15.1-rev-8541").handler()
        system = json.loads(base.replies["/cgi.lua/status", "system"])
        system["system"]["model"] = "TNA-303L-65"
        base.replies["/cgi.lua/status", "system"] = json.dumps(system).encode()
        fleet = self
        updated_config = json.loads(base.replies["/cgi.lua/config", ""])
        updated_config["network"]["zones"]["wan"]["management"]["vlan"] += 1
        updated_config = json.dumps(updated_config).encode()

        class MeasuredTachyon(base):
            def session(self):
                cookies = SimpleCookie(self.headers.get("Cookie", ""))
                token = cookies["token"].value if "token" in cookies else None
                return self.server.server_address[0], token

            def do_GET(self):
                ip, token = self.session()
                backup = self.path == "/cgi.lua/config"
                with fleet.lock:
                    fleet.polls.start(ip, token, time.monotonic(), backup=backup)
                    if not backup:
                        fleet.health_started.set()
                time.sleep(0.002)
                if backup and fleet.refresh_config.is_set():
                    self.reply(updated_config)
                else:
                    super().do_GET()

            def reply(self, body, *, cookie=None):
                url = urlsplit(self.path)
                kind = parse_qs(url.query).get("type", [""])[0]
                if (url.path, kind) == ("/cgi.lua/status", "wireless,zones"):
                    ip, token = self.session()
                    with fleet.lock:
                        super().reply(body, cookie=cookie)
                        fleet.polls.finish(ip, token, time.monotonic())
                        fleet.warmed.add(ip)
                else:
                    super().reply(body, cookie=cookie)

            def do_POST(self):
                with fleet.lock:
                    if self.path == "/cgi.lua/login":
                        ip = self.server.server_address[0]
                        token = f"fake-token-{next(fleet.tokens)}"
                        fleet.polls.logins[ip, token] = time.monotonic()
                    else:
                        fleet.device_writes += 1
                        token = None
                if token is None:
                    super().do_POST()
                else:
                    self.reply(b"{}", cookie=f"token={token}; Path=/")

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

    def seed(self, client, *, target_name="python", db_path=None, seed_firmware=True):
        if seed_firmware:
            image = b"acceptance fixture for queue preview"
            upload = json_response(client.post("/api/upload-firmware", files={
                "file": (ARTIFACT, image),
                "sha256": (None, hashlib.sha256(image).hexdigest()),
            }))
            assert upload["filename"] == ARTIFACT
        now = datetime.now(timezone.utc)
        settings_patch = {"timezone": "UTC", "schedule_enabled": "false"}
        if target_name == "python":
            settings_patch.update({
                "config_enforce_hour": (now.hour + 4) % 24,
                "config_auto_enforce": "false",
                "poller_concurrency": HEALTH_WORKERS,
                "selected_firmware_30x": ARTIFACT,
            })
        settings = json_response(client.put("/api/settings", json=settings_patch))
        assert settings["success"] is True

        if target_name == "python":
            self.previous_backup = now - timedelta(hours=23, minutes=30)
            self.seed_aged_backups(client)
        else:
            setup = client.post("/api/recovery/setup", json={})
            assert setup.status_code == 201, f"/api/recovery/setup: HTTP {setup.status_code}"
            recovery_key = setup.json()["recovery_key"]
            verified = client.post("/api/recovery/verify", json={"recovery_key": recovery_key})
            assert verified.status_code == 200, f"/api/recovery/verify: HTTP {verified.status_code}"
            self.seed_inventory(client, target_name=target_name, db_path=db_path)

    def make_backups_due(self, client, now, *, target_name="python"):
        if target_name != "python":
            return
        # Keep at least 30 minutes in the due hour, including near midnight UTC.
        zone = "Asia/Dhaka" if now.minute < 30 else "Asia/Kolkata"
        local = now.astimezone(ZoneInfo(zone))
        settings = json_response(client.put("/api/settings", json={
            "timezone": zone,
            "config_enforce_hour": local.hour,
        }))
        assert settings["success"] is True

    def seed_inventory(self, client, *, target_name="python", db_path=None):
        sites = {
            name: json_response(client.post("/api/sites", data={"name": name}))["id"]
            for name in sorted(set(self.sites.values()))
        }
        device_ids = []
        for ip in self.ips:
            if target_name == "rust":
                added = json_response(client.post("/api/aps", json={
                    "ip": ip, "username": "admin", "password": "fake-password",
                    "site_id": sites[self.sites[ip]], "vendor": "tachyon",
                    "model": "TNA-303L-65", "role": "ap", "parent_device_id": None,
                }, timeout=20))
            else:
                added = json_response(client.post("/api/aps", data={
                    "ip": ip, "username": "admin", "password": "fake-password",
                    "tower_site_id": sites[self.sites[ip]],
                }, timeout=20))
            assert added["ip"] == ip
            if target_name == "rust":
                device_ids.append(added["id"])
        if target_name == "rust":
            if db_path is None:
                raise ValueError("Rust pin approval requires the target database path.")

            started = time.monotonic()
            deadline = started + max(90, len(device_ids) * 0.105)
            approved = set()
            placeholders = ",".join("?" for _ in device_ids)
            with ThreadPoolExecutor(max_workers=8) as pool:
                while len(approved) < len(device_ids) and time.monotonic() < deadline:
                    with sqlite3.connect(f"file:{db_path}?mode=ro", uri=True, timeout=1) as db:
                        rows = db.execute(
                            f"SELECT id, pending_fingerprint FROM devices "
                            f"WHERE id IN ({placeholders}) AND pending_fingerprint IS NOT NULL "
                            f"AND pinned_fingerprint IS NULL",
                            device_ids,
                        ).fetchall()
                    pending = [(device_id, bytes(pin).hex()) for device_id, pin in rows]
                    captured = len(approved) + len(pending)

                    def approve(item):
                        device_id, fingerprint = item
                        response = client.post(
                            f"/api/devices/{device_id}/pin-approval", json={"fingerprint": fingerprint}
                        )
                        assert response.status_code == 204, (
                            f"/api/devices/{device_id}/pin-approval: HTTP {response.status_code}"
                        )
                        return device_id

                    approved.update(pool.map(approve, pending))
                    print(f"Rust pin approvals: captured {captured}/{len(device_ids)}, "
                          f"approved {len(approved)}/{len(device_ids)} "
                          f"in {time.monotonic() - started:.1f}s", flush=True)
                    if len(approved) < len(device_ids):
                        time.sleep(2)
            if len(approved) != len(device_ids):
                raise AssertionError(
                    f"Rust pin approval timed out: {len(approved)}/{len(device_ids)} "
                    f"approved in {time.monotonic() - started:.1f}s"
                )
        self.previous_hash = None
        self.previous_backup = datetime.now(timezone.utc)

    def seed_aged_backups(self, client):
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
