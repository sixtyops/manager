"""Global Stop recovery for an interrupted armed config write."""

from dataclasses import replace
from datetime import UTC, datetime
import json
import os
from pathlib import Path
import shlex
import signal
import sqlite3
import subprocess
import sys
import threading
import time
from concurrent.futures import ThreadPoolExecutor

import pytest

from acceptance.auth import complete_setup, login
from acceptance.load.test_stop import run_stop_contract
from acceptance.fakes.server import serve_fake_devices
from acceptance.fakes.tachyon import FakeTachyonConfig, _capture
from acceptance.safety.arming import arm_job
from acceptance.safety.queue_claim import create_site
from acceptance.target import REPO
from acceptance.test_inventory import verify_inventory_recovery


ISSUE = "https://github.com/sixtyops/manager/issues/1310"
MODEL = "TNA-303L-65"
FIRMWARE = "1.15.1-rev-8541"
DEVICE = "127.0.0.1"


class DeviceBarrier:
    def __init__(self, handler):
        self.base = handler
        self.entered = threading.Event()
        self.release = threading.Event()
        self.device_writes = 0
        self.lock = threading.Lock()

    def handler(self):
        barrier = self
        base = self.base

        class BarrierHandler(base):
            def do_POST(self):
                if self.path != "/cgi.lua/config":
                    return super().do_POST()
                with barrier.lock:
                    barrier.device_writes += 1
                barrier.entered.set()
                if not barrier.release.wait(8):
                    self.send_error(504)
                    return
                return super().do_POST()

        return BarrierHandler


def _command():
    command = shlex.split(os.environ.get("ACCEPTANCE_TACHYON_NTP_COMMAND", ""))
    if not command:
        default_target = (
            Path.home() / ".cache/manager/cargo-target/1.100.1-aarch64-apple-darwin"
            if sys.platform == "darwin" else Path("target")
        )
        cargo_target = Path(os.environ.get("CARGO_TARGET_DIR", default_target))
        executable = REPO / "rust" / cargo_target / "debug" / "examples" / "tachyon_ntp_probe"
        if not executable.exists():
            subprocess.run(
                ["cargo", "build", "--locked", "--example", "tachyon_ntp_probe"],
                cwd=REPO / "rust", check=True, timeout=300,
            )
        command = [str(executable)]
    return command


def _draft(device_id, ntp):
    return {
        "scope": {"level": "ap", "id": str(device_id)},
        "apply_method": "read-modify-write",
        "standard": {"ntp": ntp},
    }


def _approve(client, device_id, ntp, key):
    draft = _draft(device_id, ntp)
    preview = client.post("/api/config-jobs/preview", json=draft, timeout=10)
    assert preview.status_code == 200, preview.text
    assert preview.json()["change_class"] == "Safe", preview.json()
    response = client.post(
        "/api/config-jobs/approve",
        headers={"Idempotency-Key": key},
        json={"draft": draft, "proof": preview.json()["proof"]},
        timeout=10,
    )
    assert response.status_code == 202, response.text
    return response.json()["job_id"]


def _audit(client):
    response = client.get("/api/audit", params={"limit": 100}, timeout=10)
    assert response.status_code == 200, response.text
    return response.json()["items"]


def _wait_terminal(client, job_id, database_path, log_path):
    deadline = time.monotonic() + 15
    while time.monotonic() < deadline:
        response = client.get(f"/api/config-jobs/{job_id}", timeout=10)
        assert response.status_code == 200, response.text
        if response.json()["state"] in {"done", "failed", "cancelled", "held", "refused"}:
            return response.json()["state"]
        time.sleep(0.1)
    with sqlite3.connect(database_path) as db:
        state = db.execute("SELECT state FROM queue_jobs WHERE id=?", (job_id,)).fetchone()
        stage = db.execute(
            "SELECT state, apply_attempt_id FROM config_job_stages WHERE job_id=?", (job_id,),
        ).fetchone()
        attempts = db.execute(
            "SELECT id, outcome, finished_at FROM config_write_attempts WHERE job_id=?", (job_id,),
        ).fetchall()
        leases = db.execute("SELECT site_id, job_id, owner, expires_at FROM queue_site_leases").fetchall()
    pytest.fail(
        f"Config job {job_id} did not settle: queue={state}, stage={stage}, "
        f"attempts={attempts}, leases={leases}, log={Path(log_path).read_text(errors='replace')[-4000:]}"
    )


def _kill_process(process):
    os.killpg(process.pid, signal.SIGKILL)
    assert process.wait(timeout=5) == -signal.SIGKILL


@pytest.mark.known_bug(
    reason="Python v1 does not implement the v2 Rust armed config executor and Global Stop recovery contract.",
    issue=ISSUE,
)
@pytest.mark.timeout(30)
@pytest.mark.parametrize("recovery", ["release", "restart"], ids=["release", "restart"])
def test_interrupted_config_write_recovers_while_stopped(target, admin_password, monkeypatch, recovery):
    if target.name != "rust":
        pytest.xfail("Python v1 does not implement armed config write recovery.")

    before = _capture("management_zone_dhcp") | {
        "system": {"users": [{"username": "fake-admin", "password_hash": "synthetic-marker"}]},
        "services": {
            "ntp": {"enabled": True, "servers": ["time.old.example"]},
            "remote_syslog": {"enabled": False, "port": 5514, "proto": "tcp", "mode": "local"},
            "snmp": {"enabled": False, "v2": {"ro": {"enabled": False, "community": "old"}}},
        },
        "unknown": {"unchanged": 7},
    }
    events = []
    fake = FakeTachyonConfig(before, FIRMWARE, events)
    handler = fake.handler()
    system = json.loads(handler.replies[("/cgi.lua/status", "system")])
    system["system"]["model"] = MODEL
    handler.replies[("/cgi.lua/status", "system")] = json.dumps(system).encode()
    barrier = DeviceBarrier(handler)
    command = _command()

    with serve_fake_devices({DEVICE: barrier.handler()}) as fingerprint:
        pin = list(bytes.fromhex(fingerprint))
        with target.start() as manager, manager.client() as client:
            complete_setup(client, admin_password)
            login(client, "admin", admin_password)
            verify_inventory_recovery(client)
            site = create_site(client, "Stop in-flight")
            credentials = {"username": "loopback-admin", "password": "synthetic-community"}
            registered = client.post("/api/devices", json=credentials | {
                "site_id": site, "ip": DEVICE, "role": "ap", "vendor": "tachyon", "model": MODEL,
            })
            assert registered.status_code == 200, registered.text
            device_id = registered.json()["id"]
            hour = datetime.now(UTC).hour
            start_hour, end_hour = (hour - 1) % 24, (hour + 2) % 24
            settings = client.put("/api/settings", json={
                "schedule_enabled": "true", "timezone": "UTC",
                "schedule_days": "mon,tue,wed,thu,fri,sat,sun",
                "schedule_start_hour": str(start_hour), "schedule_end_hour": str(end_hour),
                "firmware_window_ramp_minutes": "[120]",
            })
            assert settings.status_code == 200, settings.text
            session = client.cookies["session_id"]
            origin = manager.url

        observation = subprocess.run(command, input=json.dumps({
            "database": str(target.db_path), "target_id": device_id, "site_id": site,
            "fake": f"{DEVICE}:443", "pin": pin, "origin": origin,
            "start_hour": start_hour, "end_hour": end_hour, "model": MODEL,
            **credentials, "cookie": f"session_id={session}",
        }), text=True, capture_output=True, timeout=15)
        assert observation.returncode == 0, observation.stderr
        serial = json.loads(observation.stdout)["serial"]
        assert serial
        with sqlite3.connect(target.db_path) as db:
            observed = db.execute(
                "SELECT verified_serial, pinned_fingerprint, firmware_version FROM devices WHERE id=?",
                (device_id,),
            ).fetchone()
        assert observed[0] == serial and observed[1] is not None and observed[2] == FIRMWARE

        probe = replace(target, start_command=command + ["--serve"])
        run_pool = None
        result = {}
        try:
            with monkeypatch.context() as shutdown, probe.start() as manager:
                client = manager.client()
                try:
                    login(client, "admin", admin_password)
                    first = _approve(client, device_id, "time.first.example", "stop-in-flight-first")
                    arm_job(client, target.db_path, first, datetime.now(UTC).date().isoformat())
                    run_pool = ThreadPoolExecutor(max_workers=1)

                    def run_first():
                        with manager.client(cookies=client.cookies) as runner:
                            return runner.post(f"/api/config-jobs/{first}/run", timeout=60)

                    first_run = run_pool.submit(run_first)
                    assert barrier.entered.wait(20), "The approved config write did not reach DeviceBarrier"
                    waiting = _approve(client, device_id, "time.waiting.example", "stop-in-flight-waiting")
                    arm_job(client, target.db_path, waiting, datetime.now(UTC).date().isoformat())
                    stop = client.post("/api/config/stop", json={"reason": "Interrupted config write"})
                    assert stop.status_code == 200, stop.text
                    assert first_run.done() is False
                    rows = _audit(client)
                    first_started = [row for row in rows if row["action"] == "write"
                                     and row["result"] == "started" and str(row.get("target_id")) == str(device_id)]
                    assert first_started, rows
                    pending_results = [row for row in rows if row["action"] == "write"
                                       and row["result"] == "result" and str(row.get("target_device_id")) == str(device_id)]
                    assert not pending_results, pending_results

                    if recovery == "release":
                        barrier.release.set()
                        response = first_run.result(timeout=20)
                        assert response.status_code == 200, response.text
                        assert response.json()["state"] == "done"
                        blocked = client.post(f"/api/config-jobs/{waiting}/run")
                        assert blocked.status_code == 409, blocked.text
                        refusals = ["refused-1", "refused-2"]
                        for target_id in refusals:
                            refused = client.post("/api/config-jobs", json={
                                "device_id": target_id, "changes": {"ntp": "time.refused.example"},
                            })
                            assert refused.status_code == 409, refused.text
                        rows = _audit(client)
                        assert any(row["action"] == "write" and row["result"] == "result"
                                   and str(row.get("target_id")) == str(device_id) for row in rows)
                        refused_rows = [row for row in rows if row["action"] == "write" and row["result"] == "refused"]
                        assert len(refused_rows) >= len(refusals)
                        assert barrier.device_writes == 1
                    else:
                        shutdown.setattr(__import__("acceptance.target", fromlist=["_stop_process"]),
                                         "_stop_process", _kill_process)
                        # Exit the fixture context now; its process stopper sends SIGKILL.
                        raise _RestartNow(manager, client, first, waiting, first_run)
                finally:
                    client.close()
        except _RestartNow as restart:
            result.update(first=restart.first, waiting=restart.waiting, first_run=restart.first_run)
            barrier.release.set()
            with run_pool:
                try:
                    result["first_run_response"] = result["first_run"].result(timeout=3)
                except Exception:
                    pass
            probe.start_command.append("--recover")
            with probe.start() as manager, manager.client() as client:
                login(client, "admin", admin_password)
                state = client.get("/api/config/stop")
                assert state.status_code == 200 and state.json()["stopped"] is True
                _wait_terminal(client, result["first"], target.db_path, target.work_dir / "manager.log")
                blocked = client.post(f"/api/config-jobs/{result['waiting']}/run")
                assert blocked.status_code == 409, blocked.text
                for target_id in ("refused-1", "refused-2"):
                    refused = client.post("/api/config-jobs", json={
                        "device_id": target_id, "changes": {"ntp": "time.refused.example"},
                    })
                    assert refused.status_code == 409, refused.text
                rows = _audit(client)
                assert any(row["action"] == "write" and row["result"] == "result"
                           and str(row.get("target_id")) == str(device_id) for row in rows)
                stop_row = next(row for row in rows if row["action"] == "stop" and row["result"] == "accepted")
                assert not [row for row in rows if row["action"] == "write" and row["result"] == "started"
                            and row.get("id", 0) > stop_row["id"]]
                assert barrier.device_writes == 1


@pytest.mark.timeout(180)
@pytest.mark.parametrize("recover_through_restart", [False, True], ids=["release", "restart"])
def test_two_device_stop_smoke(target, admin_password, monkeypatch, recover_through_restart):
    if target.name != "rust":
        pytest.skip("The local Stop smoke test covers the Rust acceptance probe.")
    run_stop_contract(
        target,
        admin_password,
        monkeypatch,
        recover_through_restart,
        fleet_size=2,
        refusal_count=1,
        device_ips=("127.0.0.1", "::1"),
    )


class _RestartNow(Exception):
    def __init__(self, manager, client, first, waiting, first_run):
        self.manager = manager
        self.client = client
        self.first = first
        self.waiting = waiting
        self.first_run = first_run
