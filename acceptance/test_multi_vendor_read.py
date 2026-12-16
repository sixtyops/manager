"""Verify multi-vendor reads and encrypted backup through the public API."""

import sqlite3
import time
from hashlib import sha256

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
                (epmp, "cambium", "ePMP AX", "fixture", "fixture"),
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
            for device, vendor, model, filename, running, target_version in [
                (epmp, "cambium", "ePMP AX", "epmp-ax-5.11.1.img", "5.11.0", "5.11.1"),
                (wave, "ubiquiti", "Wave-Nano", "02da-wave-2.4.0.bin", "2.3.4", "2.4.0"),
            ]:
                device_id = ids[device.ip]
                image = f"offline {vendor} admission image".encode()
                digest = sha256(image).hexdigest()
                admin.post("/api/upload-firmware", files={
                    "file": (filename, image),
                    "sha256": (None, digest),
                }).raise_for_status()
                release = {
                    "sha256": digest, "vendor": vendor, "model": model,
                    "running_version": running, "target_version": target_version,
                }
                admin.post("/api/firmware/approve", json=release).raise_for_status()
                if vendor == "cambium":
                    pin = admin.post("/api/firmware/targets", json={
                        "vendor": vendor, "family": "epmp-ax", "version": target_version,
                    }).raise_for_status().json()
                    assert pin["target"]["sha256"] == digest
                    assert pin["target"]["pinned"] is True
                eligibility = admin.get("/api/firmware/eligibility", params=release)
                assert eligibility.raise_for_status().json() == {"eligible": False}
                attempt = admin.post("/api/firmware/attempts", json={
                    "device_id": device_id,
                    "sha256": digest,
                })
                assert attempt.status_code == 409, attempt.text
                assert attempt.json()["detail"] == "This firmware combination has no bench proof."
                rollout = admin.post("/api/firmware/rollouts", json={
                    "device_ids": [device_id],
                    "sha256": digest,
                    "window_key": "fake-radio-admission",
                    "cutoff_utc_ms": int((time.time() + 600) * 1000),
                    "ramp_ordinal": 1,
                })
                assert rollout.status_code == 400, rollout.text
                assert rollout.json()["detail"] == "no eligible devices with bench evidence"
            assert epmp.write_requests == []
            assert wave.write_requests == []
