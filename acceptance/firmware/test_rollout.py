"""Exercise serial firmware rollout behavior through the Rust public API."""

from datetime import datetime, timedelta, timezone
from hashlib import sha256
import sqlite3
import time

import pytest

from acceptance.auth import complete_setup, login
from acceptance.fakes import serve_fake_devices
from acceptance.fakes.tachyon_firmware import firmware_handler
from acceptance.safety.arming import arm_firmware_attempt

AP_IP = "127.0.0.1"
CPE_IP = "::1"
AP2_IP = "127.1.0.2"
CPE2_IP = "::2"
IMAGE = "tna-30x-1.15.1-r55177.bin"
RUNNING = "1.12.3.55002"
TARGET = "1.15.1.55177"


def register_device(client, manager, *, site_id, ip, role, fingerprint, parent_id=None):
    body = {
        "site_id": site_id,
        "ip": ip,
        "vendor": "tachyon",
        "model": "TNA-301",
        "role": role,
        "username": "rollout-radio",
        "password": "rollout-radio-password",
    }
    if parent_id is not None:
        body["parent_device_id"] = parent_id
    device = client.post("/api/devices", json=body).raise_for_status().json()
    deadline = time.monotonic() + 15
    while True:
        approved = client.post(
            f"/api/devices/{device['id']}/pin-approval",
            json={"fingerprint": fingerprint},
        )
        if approved.status_code == 204:
            break
        assert approved.status_code == 409, approved.text
        assert time.monotonic() < deadline, approved.text
        time.sleep(0.1)
    deadline = time.monotonic() + 30
    while True:
        with sqlite3.connect(manager.db_path) as database:
            row = database.execute(
                "SELECT verified_serial, firmware_version, pinned_fingerprint "
                "FROM devices WHERE id=?",
                (device["id"],),
            ).fetchone()
        if row and row[0] and row[1] == RUNNING and row[2]:
            return device["id"]
        assert time.monotonic() < deadline, row
        time.sleep(0.1)


def prepare_rollout(client, manager, fingerprint, sha, *, window_key, ramp_ordinal=1):
    recovery = client.post("/api/recovery/setup", json={}).raise_for_status().json()
    assert client.post(
        "/api/recovery/verify", json={"recovery_key": recovery["recovery_key"]},
    ).status_code == 200
    site = client.post(
        "/api/sites", json={"name": f"Firmware rollout {window_key}"},
    ).raise_for_status().json()
    ap_id = register_device(
        client, manager, site_id=site["id"], ip=AP_IP, role="ap", fingerprint=fingerprint,
    )
    cpe_id = register_device(
        client, manager, site_id=site["id"], ip=CPE_IP, role="cpe",
        fingerprint=fingerprint, parent_id=ap_id,
    )
    content = b"rollout firmware image"
    assert sha256(content).hexdigest() == sha
    uploaded = client.post(
        "/api/upload-firmware",
        files={"file": (IMAGE, content), "sha256": (None, sha)},
    )
    assert uploaded.status_code == 200, uploaded.text
    approval = client.post("/api/firmware/approve", json={
        "sha256": sha,
        "vendor": "tachyon",
        "model": "TNA-301",
        "running_version": RUNNING,
        "target_version": TARGET,
    })
    assert approval.status_code == 200, approval.text
    response = client.post("/api/firmware/rollouts", json={
        "sha256": sha,
        "device_ids": [ap_id, cpe_id],
        "window_key": window_key,
        "cutoff_utc_ms": int((datetime.now(timezone.utc) + timedelta(minutes=10)).timestamp() * 1000),
        "ramp_ordinal": ramp_ordinal,
    })
    assert response.status_code == 201, response.text
    rollout = response.json()
    assert [member["device_id"] for member in rollout["members"]] == [cpe_id, ap_id]
    assert [member["kind"] for member in rollout["members"]] == ["cpe", "ap"]
    return rollout, cpe_id, ap_id


def step_and_wait(client, rollout_id, device_ids, **body):
    path = f"/api/firmware/rollouts/{rollout_id}"
    response = client.post(f"{path}/step", json=body, timeout=30)
    assert response.status_code == 202, response.text
    deadline = time.monotonic() + 30
    while True:
        rollout = client.get(path).raise_for_status().json()
        succeeded = {
            member["device_id"] for member in rollout["members"]
            if member["status"] == "succeeded"
        }
        if succeeded.issuperset(device_ids):
            return rollout
        assert rollout["status"] != "held" and time.monotonic() < deadline, rollout
        time.sleep(0.1)


@pytest.mark.known_bug(
    reason="Python v1 does not implement the v2 Rust /api/firmware/rollouts API.",
    issue="https://github.com/sixtyops/manager/issues/1328",
)
def test_rollout_step_concurrency_validation_and_empty_body(target, admin_password):
    requests, writes = [], []
    handlers = {
        AP_IP: firmware_handler(AP_IP, requests, version=RUNNING, write_attempts=writes),
        CPE_IP: firmware_handler(CPE_IP, requests, version=RUNNING, write_attempts=writes, role="cpe"),
    }
    with serve_fake_devices(handlers) as fingerprint, target.start(fake_device_ips=(AP_IP, CPE_IP)) as manager, manager.client() as client:
        complete_setup(client, admin_password)
        login(client, "admin", admin_password)
        digest = sha256(b"rollout firmware image").hexdigest()
        rollout, _, _ = prepare_rollout(client, manager, fingerprint, digest, window_key=datetime.now(timezone.utc).date().isoformat())
        arm_firmware_attempt(client, rollout["plan_digest"], rollout["window_key"])
        path = f"/api/firmware/rollouts/{rollout['id']}/step"
        assert client.post(path, json={"max_concurrent": 2}).status_code == 409
        assert client.post(path, json={"max_concurrent": 0}).status_code == 400
        assert client.post(path, json={"max_concurrent": 17}).status_code == 400
        response = client.post(path, timeout=300)
        assert response.status_code == 202, response.text


@pytest.mark.known_bug(
    reason="Python v1 does not implement Rust v2 /api/firmware/rollouts parallel waves.",
    issue="https://github.com/sixtyops/manager/issues/1328",
)
def test_post_soak_cross_site_parallel_wave(target, admin_password):
    requests, writes = [], []
    ips = (AP_IP, CPE_IP, AP2_IP, CPE2_IP)
    handlers = {
        ip: firmware_handler(ip, requests, version=RUNNING, write_attempts=writes,
                             strict_update=True, role="cpe" if ip in (CPE_IP, CPE2_IP) else "ap")
        for ip in ips
    }
    with serve_fake_devices(handlers) as fingerprint, target.start(fake_device_ips=ips) as manager, manager.client() as client:
        complete_setup(client, admin_password)
        login(client, "admin", admin_password)
        recovery = client.post("/api/recovery/setup", json={}).raise_for_status().json()
        assert client.post("/api/recovery/verify", json={"recovery_key": recovery["recovery_key"]}).status_code == 200
        site_a = client.post("/api/sites", json={"name": "Rollout site A"}).raise_for_status().json()["id"]
        site_b = client.post("/api/sites", json={"name": "Rollout site B"}).raise_for_status().json()["id"]
        ap_a = register_device(client, manager, site_id=site_a, ip=AP_IP, role="ap", fingerprint=fingerprint)
        cpe_a = register_device(client, manager, site_id=site_a, ip=CPE_IP, role="cpe", fingerprint=fingerprint, parent_id=ap_a)
        ap_b = register_device(client, manager, site_id=site_b, ip=AP2_IP, role="ap", fingerprint=fingerprint)
        cpe_b = register_device(client, manager, site_id=site_b, ip=CPE2_IP, role="cpe", fingerprint=fingerprint, parent_id=ap_b)
        content = b"rollout firmware image"
        digest = sha256(content).hexdigest()
        uploaded = client.post("/api/upload-firmware", files={"file": (IMAGE, content), "sha256": (None, digest)})
        assert uploaded.status_code == 200, uploaded.text
        assert client.post("/api/firmware/approve", json={"sha256": digest, "vendor": "tachyon", "model": "TNA-301", "running_version": RUNNING, "target_version": TARGET}).status_code == 200
        window = datetime.now(timezone.utc).date().isoformat()
        created = client.post("/api/firmware/rollouts", json={"sha256": digest, "device_ids": [ap_a, cpe_a, ap_b, cpe_b], "window_key": window, "cutoff_utc_ms": int((datetime.now(timezone.utc) + timedelta(minutes=10)).timestamp() * 1000), "ramp_ordinal": 2})
        assert created.status_code == 201, created.text
        rollout = created.json()
        arm_firmware_attempt(client, rollout["plan_digest"], window)
        first = step_and_wait(client, rollout["id"], [cpe_a, cpe_b], max_concurrent=2)
        assert first["status"] == "running"
        assert sorted(entry[0] for entry in writes if entry[1] == "PUT") == sorted((CPE_IP, CPE2_IP))
        completed = step_and_wait(client, rollout["id"], [ap_a, ap_b], max_concurrent=2)
        assert completed["status"] == "complete"
        assert sorted(entry[0] for entry in writes if entry[1] == "PUT") == sorted(ips)


@pytest.mark.known_bug(
    reason="Python v1 does not implement the v2 Rust /api/firmware/rollouts API.",
    issue="https://github.com/sixtyops/manager/issues/1297",
)
def test_rollout_arms_once_snapshots_and_updates_cpe_before_ap(
    target, admin_password,
):
    requests = []
    writes = []
    handlers = {
        AP_IP: firmware_handler(AP_IP, requests, version=RUNNING, write_attempts=writes,
                               strict_update=True),
        CPE_IP: firmware_handler(CPE_IP, requests, version=RUNNING, write_attempts=writes,
                                 strict_update=True, role="cpe"),
    }
    with serve_fake_devices(handlers) as fingerprint, target.start(
        fake_device_ips=(AP_IP, CPE_IP),
    ) as manager, manager.client() as client:
        complete_setup(client, admin_password)
        login(client, "admin", admin_password)
        window = datetime.now(timezone.utc).date().isoformat()
        digest = sha256(b"rollout firmware image").hexdigest()
        rollout, cpe_id, ap_id = prepare_rollout(
            client, manager, fingerprint, digest, window_key=window,
        )
        unarmed = client.post(f"/api/firmware/rollouts/{rollout['id']}/step")
        assert unarmed.status_code == 409
        assert writes == []
        arm_firmware_attempt(client, rollout["plan_digest"], window)
        first = step_and_wait(client, rollout["id"], [cpe_id])
        assert first["status"] == "running"
        assert [entry[0] for entry in writes if entry[1] == "PUT"] == [CPE_IP]
        with sqlite3.connect(manager.db_path) as database:
            assert database.execute(
                "SELECT count(*) FROM config_snapshots WHERE device_id=? AND ciphertext!=''",
                (cpe_id,),
            ).fetchone()[0] >= 1
        cpe_config = next(i for i, entry in enumerate(requests)
                          if entry[0] == CPE_IP and entry[1:3] == ("GET", "/cgi.lua/config"))
        cpe_update = next(i for i, entry in enumerate(requests)
                          if entry[0] == CPE_IP and entry[1:3] == ("PUT", "/cgi.lua/update"))
        assert cpe_config < cpe_update
        second = step_and_wait(client, rollout["id"], [ap_id])
        assert second["status"] == "complete"
        assert [entry[0] for entry in writes if entry[1] == "PUT"] == [CPE_IP, AP_IP]
        assert [member["device_id"] for member in second["members"]] == [cpe_id, ap_id]


@pytest.mark.known_bug(
    reason="Python v1 does not implement the v2 Rust /api/firmware/rollouts API.",
    issue="https://github.com/sixtyops/manager/issues/1297",
)
def test_rollout_halts_on_failure_and_resume_retries_head_first(target, admin_password):
    requests = []
    writes = []
    fault = {"value": True}
    handlers = {
        AP_IP: firmware_handler(AP_IP, requests, version=RUNNING, write_attempts=writes,
                               strict_update=True),
        CPE_IP: firmware_handler(CPE_IP, requests, version=RUNNING, write_attempts=writes,
                                 strict_update=True, role="cpe", fail_config_read=fault),
    }
    with serve_fake_devices(handlers) as fingerprint, target.start(
        fake_device_ips=(AP_IP, CPE_IP),
    ) as manager, manager.client() as client:
        complete_setup(client, admin_password)
        login(client, "admin", admin_password)
        window = datetime.now(timezone.utc).date().isoformat()
        digest = sha256(b"rollout firmware image").hexdigest()
        rollout, cpe_id, ap_id = prepare_rollout(
            client, manager, fingerprint, digest, window_key=window,
        )
        arm_firmware_attempt(client, rollout["plan_digest"], window)
        failed = client.post(f"/api/firmware/rollouts/{rollout['id']}/step", timeout=300)
        assert failed.status_code == 409, failed.text
        held = client.get(f"/api/firmware/rollouts/{rollout['id']}").raise_for_status().json()
        assert held["status"] == "held"
        assert held["held_device_id"] == cpe_id
        assert writes == []
        assert not any(entry[0] == AP_IP and entry[1] == "PUT" for entry in writes)
        fault["value"] = False
        resumed = client.post(f"/api/firmware/rollouts/{rollout['id']}/resume", json={
            "resume_key": "retry-head-after-fault-clear",
        })
        assert resumed.status_code == 200, resumed.text
        step_and_wait(client, rollout["id"], [cpe_id])
        assert [entry[0] for entry in writes if entry[1] == "PUT"] == [CPE_IP]
        completed = step_and_wait(client, rollout["id"], [ap_id])
        assert completed["status"] == "complete"
        assert [entry[0] for entry in writes if entry[1] == "PUT"] == [CPE_IP, AP_IP]


def test_version_mismatch_releases_site_for_polling(target, admin_password):
    requests = []
    writes = []
    handlers = {
        AP_IP: firmware_handler(AP_IP, requests, version=RUNNING, write_attempts=writes),
        CPE_IP: firmware_handler(CPE_IP, requests, version=RUNNING, write_attempts=writes,
                                 strict_update=True, role="cpe", installed_version=RUNNING),
    }
    with serve_fake_devices(handlers) as fingerprint, target.start(
        fake_device_ips=(AP_IP, CPE_IP),
    ) as manager, manager.client() as client:
        complete_setup(client, admin_password)
        login(client, "admin", admin_password)
        window = datetime.now(timezone.utc).date().isoformat()
        digest = sha256(b"rollout firmware image").hexdigest()
        rollout, cpe_id, ap_id = prepare_rollout(client, manager, fingerprint, digest,
                                                 window_key=window)
        path = f"/api/firmware/rollouts/{rollout['id']}"
        arm_firmware_attempt(client, rollout["plan_digest"], window)
        assert client.post(f"{path}/step").status_code == 202
        deadline = time.monotonic() + 30
        while True:
            held = client.get(path).raise_for_status().json()
            if held["status"] == "held":
                break
            assert time.monotonic() < deadline, held
            time.sleep(0.1)
        assert held["held_reason"] == "version_mismatch"
        assert held["held_device_id"] == cpe_id
        failed, stopped = held["halt_evidence"][-2:]
        assert (failed["event"], stopped["event"]) == ("member_failed", "rollout_held")
        assert failed["device_id"] == cpe_id
        assert failed["attempt_outcome"] == "version_mismatch"
        assert failed["last_phase"] == "verifying"
        assert failed["observed_version"] == RUNNING
        live = client.get("/api/firmware/live").raise_for_status().json()
        assert live["halt_evidence"] == [failed, stopped]
        assert writes == [(CPE_IP, "PUT", "/cgi.lua/update"), (CPE_IP, "POST", "/cgi.lua/update")]
        with sqlite3.connect(manager.db_path) as database:
            assert database.execute(
                "SELECT count(*) FROM queue_site_leases WHERE owner GLOB 'firmware-attempt-*'",
            ).fetchone()[0] == 0
            assert database.execute(
                "SELECT json_extract(detail_json,'$.observed_version'), "
                "json_extract(detail_json,'$.target_version') FROM audit_events "
                "WHERE action='firmware.attempt.version_mismatch'",
            ).fetchone() == (RUNNING, TARGET)
            database.execute(
                "UPDATE devices SET next_poll_at=0, poll_revision=poll_revision+1 WHERE id IN (?, ?)",
                (cpe_id, ap_id),
            )
        deadline = time.monotonic() + 15
        while True:
            with sqlite3.connect(manager.db_path) as database:
                pending = database.execute(
                    "SELECT count(*) FROM devices WHERE id IN (?, ?) AND next_poll_at=0",
                    (cpe_id, ap_id),
                ).fetchone()[0]
            if pending == 0:
                break
            assert time.monotonic() < deadline, "Polls did not resume for the held site."
            time.sleep(0.1)
        assert client.post(f"{path}/resume", json={"resume_key": "without-readback"}).status_code == 409
        assert client.post(f"{path}/step").status_code == 409
        assert client.get(path).raise_for_status().json()["status"] == "held"
        assert len(writes) == 2


@pytest.mark.known_bug(
    reason="Python v1 does not implement the v2 Rust /api/firmware/rollouts API.",
    issue="https://github.com/sixtyops/manager/issues/1297",
)
def test_global_stop_holds_rollout_without_writes_and_cancel_is_public(target, admin_password):
    requests = []
    writes = []
    handlers = {
        AP_IP: firmware_handler(AP_IP, requests, version=RUNNING, write_attempts=writes),
        CPE_IP: firmware_handler(CPE_IP, requests, version=RUNNING, write_attempts=writes,
                                 role="cpe"),
    }
    with serve_fake_devices(handlers) as fingerprint, target.start(
        fake_device_ips=(AP_IP, CPE_IP),
    ) as manager, manager.client() as client:
        complete_setup(client, admin_password)
        login(client, "admin", admin_password)
        digest = sha256(b"rollout firmware image").hexdigest()
        rollout, _cpe_id, _ap_id = prepare_rollout(
            client, manager, fingerprint, digest, window_key="global-stop-window",
        )
        stopped = client.post("/api/config/stop", json={"stopped": True, "reason": "acceptance"})
        assert stopped.status_code == 200, stopped.text
        held = client.post(f"/api/firmware/rollouts/{rollout['id']}/step")
        assert held.status_code == 200, held.text
        assert held.json()["status"] == "held"
        assert held.json()["held_reason"] == "stop"
        assert writes == []
        cancelled = client.post(f"/api/firmware/rollouts/{rollout['id']}/cancel")
        assert cancelled.status_code == 200, cancelled.text
        assert cancelled.json()["status"] == "cancelled"
