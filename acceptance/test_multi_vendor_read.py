"""Verify multi-vendor reads and encrypted backup through the public API."""

import sqlite3
import time

import pytest

from . import target as target_harness
from .auth import complete_setup, login
from .fakes.epmp import FakeEPMP
from .fakes.server import serve_fake_devices
from .fakes.wave import FakeWave


@pytest.mark.known_bug(
    reason="Python v1 only supports Tachyon polling/backups and does not implement Cambium ePMP or Ubiquiti Wave.",
    issue="https://github.com/sixtyops/manager/issues/1300",
)
def test_cambium_and_wave_discovery_poll_and_config_backup(target, admin_password):
    epmp = FakeEPMP("127.0.0.1", role="AP", production_read=True)
    wave = FakeWave(
        "::1",
        ap_mode=True,
        extra_config={
            "network": {"interfaces": {"data": {"mgmtVLAN": 12}}},
            "services": {"snmpAgent": {"enabled": False}},
        },
    )
    with serve_fake_devices({epmp.ip: epmp.handler(), wave.ip: wave.handler()}) as fingerprint:
        with target.start(fake_device_ips=(epmp.ip, wave.ip)) as manager, manager.client() as admin:
            complete_setup(admin, admin_password)
            login(admin, "admin", admin_password)
            recovery = admin.post("/api/recovery/setup", json={})
            assert recovery.status_code == 201
            assert admin.post("/api/recovery/verify", json={
                "recovery_key": recovery.json()["recovery_key"],
            }).status_code == 200
            site = admin.post("/api/sites", json={"name": "Multi-vendor read"})
            assert site.status_code == 200
            site_id = site.json()["id"]
            devices = [
                (epmp, "cambium", "ePMP 4600", "fixture", "fixture"),
                (wave, "ubiquiti", "Wave-Nano", "admin", "fake"),
            ]
            ids = {}
            for device, vendor, model, username, password in devices:
                added = admin.post("/api/devices", json={
                    "ip": device.ip, "site_id": site_id, "vendor": vendor,
                    "model": model, "role": "ap", "username": username,
                    "password": password,
                })
                assert added.status_code == 200, added.text
                device_id = added.json()["id"]
                ids[device.ip] = device_id
                approval = f"/api/devices/{device_id}/pin-approval"
                deadline = time.monotonic() + 10
                approved = False
                while time.monotonic() < deadline:
                    response = admin.post(approval, json={"fingerprint": fingerprint})
                    assert response.status_code in (204, 409)
                    if response.status_code == 204:
                        approved = True
                        break
                    time.sleep(0.1)
                assert approved

            deadline = time.monotonic() + 20
            while time.monotonic() < deadline:
                aps = admin.get("/api/aps").json()["aps"]
                if all(any(row["id"] == ids[device.ip] and row["status"] == "online" for row in aps)
                       for device, *_ in devices):
                    break
                time.sleep(0.1)
            assert all(any(row["id"] == ids[device.ip] and row["status"] == "online" for row in aps)
                       for device, *_ in devices), {"aps": aps, "wave_requests": wave.requests}
            with sqlite3.connect(manager.db_path) as database:
                serials = dict(database.execute(
                    "SELECT ip, verified_serial FROM devices WHERE id IN (?, ?)",
                    (ids[epmp.ip], ids[wave.ip]),
                ))
            assert all(serials.values())

            for index, (device, *_rest) in enumerate(devices):
                started = admin.post(
                    f"/api/configs/{device.ip}/poll",
                    headers={"Idempotency-Key": f"multi-vendor-{index}"},
                )
                assert started.status_code == 202, started.text
                status_url = started.json()["status_url"]
                deadline = time.monotonic() + 20
                while time.monotonic() < deadline:
                    status = admin.get(status_url)
                    if status.status_code == 200:
                        break
                    time.sleep(0.1)
                assert status.status_code == 200
            with sqlite3.connect(manager.db_path) as database:
                count = database.execute(
                    "SELECT count(*) FROM config_snapshots WHERE device_id IN (?, ?)",
                    (ids[epmp.ip], ids[wave.ip]),
                ).fetchone()[0]
            assert count == 2
            assert epmp.write_requests == []
            assert wave.write_requests == []
