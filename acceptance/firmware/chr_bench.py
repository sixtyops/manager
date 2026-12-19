"""Run the manual attempt against a disposable loopback SSH and SFTP simulator."""
import asyncio
import hashlib
import json
import os
from pathlib import Path
import re
import secrets
import sqlite3
import sys
import tempfile

import asyncssh

from acceptance.auth import complete_setup, login
from acceptance.safety.arming import arm_firmware_attempt
from acceptance.target import Target

IMAGE = "routeros-7.21.5-arm64.npk"
DIGEST = "0767922483a21753dd3208a878e3d307a3a94a38468eaeb317e54245cc0efc3b"
ATTEMPTS = "/api/firmware/attempts"


class Login(asyncssh.SSHServer):
    def password_auth_supported(self):
        return True

    def validate_password(self, username, password):
        return username == "fixture" and password == "fixture"


class Guest:
    def __init__(self, directory, fault):
        self.root = directory
        self.fault = fault
        self.running = "7.20.8"
        self.reboots = 0
        self.injected = False
        self.after = 0

    def command(self, proc):
        cmd = proc.command
        image = self.root / IMAGE
        if cmd == "/system resource print":
            body = f"version: {self.running} (long-term)\narchitecture-name: arm64\nboard-name: CHR\nplatform: MikroTik"
        elif cmd == "/system license print":
            body = "system-id: Test123\nlevel: free"
        elif cmd in ("/interface ethernet print terse without-paging",
                     "/ip neighbor print terse without-paging"):
            body = ""
        elif cmd.startswith(":put [/system resource get architecture-name]"):
            count = int(image.exists())
            uptime = "00:00:05" if self.reboots else "3d00:00:00"
            body = f"arm64\n90000000\n{uptime}\n1\n{self.running}\n{count}\n{count}"
        elif marker := re.fullmatch(r'/export terse; :put "(manager-end-[a-f0-9]{32})"', cmd):
            body = (f"# 2026-12-17 by RouterOS {self.running}\n"
                    f"/interface vlan add vlan-id=12 comment=fixture-private\n{marker[1]}")
        elif marker := re.fullmatch(r'/interface export terse; :put "(manager-end-[a-f0-9]{32})"', cmd):
            if image.exists() and not self.injected:
                self.injected = True
                if self.fault == "corrupt":
                    with image.open("r+b") as staged:
                        staged.write(bytes([staged.read(1)[0] ^ 1]))
                if self.fault in {"stop", "pin"}:
                    with sqlite3.connect(self.db) as conn:
                        if self.fault == "stop":
                            conn.execute("UPDATE config_stop SET stopped_at=unixepoch(),actor='test',reason='stop' WHERE singleton=1")
                        else:
                            conn.execute("UPDATE devices SET pinned_fingerprint=zeroblob(32) WHERE id=1")
            if self.reboots:
                self.after += 1
            vlan = 13 if self.fault == "drift" and self.reboots else 12
            body = (f"# 2026-12-17 by RouterOS {self.running}\n"
                    f"/interface vlan add vlan-id={vlan} comment=fixture-private\n{marker[1]}")
        elif cmd == "/system reboot":
            self.reboots += 1
            assert self.reboots == 1 and hashlib.sha256(image.read_bytes()).hexdigest() == DIGEST
            self.running = "7.21.5"
            image.unlink()
            proc.close()
            return
        else:
            proc.exit(1)
            return
        proc.stdout.write(body + "\n")
        proc.exit(0)


def exercise(work, binary, port, pin, image, guest):
    target = Target("rust", work, [
        "env", f"SIXTYOPS_BENCH_DISPOSABLE_CHR=127.0.0.1:{port}",
        "MANAGER_CONFIG_WORKER_ENABLED=false", "MANAGER_FIRMWARE_WORKER_ENABLED=false",
        str(binary),
    ])
    guest.db = target.db_path
    with target.start() as manager, manager.client() as client:
        password = secrets.token_urlsafe(30)
        complete_setup(client, password)
        login(client, "admin", password)
        setup = client.post("/api/recovery/setup", json={}).json()
        assert client.post("/api/recovery/verify", json={"recovery_key": setup["recovery_key"]}).is_success
        assert client.post("/api/secrets", json={
            "name": "test-chr", "value": json.dumps({"username": "fixture", "password": "fixture"}),
        }).is_success
        with sqlite3.connect(target.db_path) as db:
            db.execute("INSERT INTO sites(id,name) VALUES (1,'isolated')")
            db.execute("UPDATE secret_versions SET state='verified' WHERE secret_id='test-chr'")
            db.execute("""INSERT INTO devices (id,ip,site_id,vendor,model,role,secret_id,secret_version,
                verified_serial,pinned_fingerprint,pin_approved_by,pin_approved_at,firmware_version,
                pin_transport,next_poll_at) VALUES (1,'127.0.0.1',1,'mikrotik','CHR','router','test-chr',1,
                'chr:Test123',?,'fixture',unixepoch(),'7.20.8','ssh',253402300799000)""", (pin,))
        assert client.post("/api/upload-firmware", files={
            "file": (IMAGE, image), "sha256": (None, DIGEST),
        }).is_success
        approval = dict(vendor="mikrotik", model="CHR", running_version="7.20.8",
                        target_version="7.21.5", sha256=DIGEST)
        assert not client.post("/api/firmware/approve", json={**approval, "model": "E60iUGS"}).is_success
        assert client.post("/api/firmware/approve", json=approval).is_success
        preview = "/api/firmware/eligibility"
        assert client.get(preview, params=approval).json() == {"eligible": True}
        for change in ({"model": "E60iUGS"}, {"sha256": "0" * 64}, {"target_version": "7.22"}):
            assert client.get(preview, params={**approval, **change}).json() == {"eligible": False}
        fields = dict(device_id=1, sha256=DIGEST, window_key="fixture")
        denied = client.post(ATTEMPTS, json=fields)
        assert denied.status_code == 409 and "YubiKey" in denied.text, denied.status_code
        assert db.execute("SELECT count(*) FROM firmware_attempts").fetchone()[0] == 0
        plan = hashlib.sha256(f"firmware_attempt:v1:1:{DIGEST}:CHR:7.20.8:7.21.5".encode()).hexdigest()
        arm_firmware_attempt(client, plan, "fixture")
        assert client.post(ATTEMPTS, json={**fields, "window_key": "wrong"}).status_code == 409
        assert not (guest.root / IMAGE).exists()
        result = client.post(ATTEMPTS, json=fields, timeout=120)
        state = db.execute("SELECT state,outcome FROM firmware_attempts").fetchall()
        print(guest.fault, result.status_code, state, guest.reboots, flush=True)
        assert len(state) == 1 and state[0][0] == ("held" if guest.fault else "succeeded")
        assert guest.injected
        assert guest.reboots == (0 if guest.fault in {"stop", "pin", "corrupt"} else 1)
        if not guest.fault:
            assert guest.after >= 2
        assert db.execute("SELECT count(*) FROM armed_grants WHERE consumed_at IS NOT NULL").fetchone()[0] == 1
        assert db.execute("SELECT count(*) FROM config_snapshots").fetchone()[0] == 1
        assert "fixture-private" not in (work / "manager.log").read_text()
        db.close()


async def main(binary, package):
    image = package.read_bytes()
    assert hashlib.sha256(image).hexdigest() == DIGEST
    for fault in ("corrupt", "stop", "pin", "", "drift"):
        with tempfile.TemporaryDirectory() as tmp:
            work = Path(tmp)
            root = work / "guest"
            root.mkdir()
            guest = Guest(root, fault)
            key = asyncssh.generate_private_key("ssh-ed25519")
            pin = hashlib.sha256(key.public_data).digest()
            async with await asyncssh.create_server(
                Login, "127.0.0.1", 0, server_host_keys=[key], server_version="ROSSSH",
                process_factory=guest.command,
                sftp_factory=lambda channel: asyncssh.SFTPServer(channel, chroot=os.fsencode(root)),
            ) as server:
                await asyncio.to_thread(exercise, work, binary, server.get_port(), pin, image, guest)


if __name__ == "__main__":
    asyncio.run(main(Path(sys.argv[1]).resolve(), Path(sys.argv[2])))
