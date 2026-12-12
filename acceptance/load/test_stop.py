"""Check write admission after Stop while the full fleet is polling."""

from dataclasses import replace
import json
import os
from pathlib import Path
import shlex
import signal
import sqlite3
import subprocess
import sys
import time
from collections import Counter
from concurrent.futures import ThreadPoolExecutor
from datetime import UTC, datetime
from threading import Event
from urllib.parse import urlsplit

import pytest

from acceptance import target as target_harness
from acceptance.auth import complete_setup, login
from acceptance.fakes import serve_fake_devices, server
from acceptance.fakes.tachyon import FakeTachyonConfig, _capture
from acceptance.safety.arming import arm_job
from acceptance.target import REPO

from .measure import record
from .workload import Fleet, all_aps, json_response

pytestmark = [
    pytest.mark.skipif(os.environ.get("ACCEPTANCE_LOAD") != "1", reason="Opt-in Linux load stage"),
    pytest.mark.skipif(sys.platform != "linux", reason="Requires Linux loopback and procfs"),
    pytest.mark.timeout(360),
]

STOP_ISSUE = "https://github.com/sixtyops/manager/issues/1074"
AUDIT_LIMIT = 100
CONFIG_PATH = "/cgi.lua/config"
PENDING_STATES = {"queued", "running", "dispatching"}
SETTLED_STATES = {"completed", "done", "failed", "cancelled", "refused", "held"}


class StopUnavailable(Exception):
    pass


class DeviceBarrier:
    def __init__(self, fleet):
        self.fleet = fleet
        self.write_ip = fleet.ips[0]
        self.poll_ip = fleet.ips[min(100, len(fleet.ips) - 1)]
        self.write_in_flight = Event()
        self.watch_polls = Event()
        self.poll_in_flight = Event()
        self.release = Event()
        self.expired = Event()
        self.post_paths = []

    def hold(self):
        if not self.release.wait(45):
            self.expired.set()

    def handlers(self):
        handlers = self.fleet.handlers()
        barrier = self
        write_base = handlers[self.write_ip]
        before = _capture("management_zone_dhcp") | {
            "system": {"users": [{"username": "fake-admin", "password_hash": "synthetic-marker"}]},
            "services": {
                "ntp": {"enabled": True, "servers": ["time.old.example"]},
                "remote_syslog": {"enabled": False, "port": 5514, "proto": "tcp", "mode": "local"},
                "snmp": {"enabled": False, "v2": {"ro": {"enabled": False, "community": "old"}}},
            },
            "unknown": {"unchanged": 7},
        }
        fake_config = FakeTachyonConfig(before, "1.15.1-rev-8541", [])
        fake_handler = fake_config.handler()
        system = json.loads(fake_handler.replies["/cgi.lua/status", "system"])
        system["system"]["model"] = "TNA-303L-65"
        system["system"]["serial"] = "LOAD-000000"
        fake_handler.replies["/cgi.lua/status", "system"] = json.dumps(system).encode()

        class WriteHandler(write_base):
            def do_POST(self):
                with barrier.fleet.lock:
                    barrier.post_paths.append(self.path)
                if self.path == "/cgi.lua/login":
                    self.rfile.read(int(self.headers["Content-Length"]))
                    with barrier.fleet.lock:
                        token = "fake-token"
                        barrier.fleet.polls.logins[barrier.write_ip, token] = time.monotonic()
                    return self.reply(b"{}", cookie=f"token={token}; Path=/")
                if self.path in (f"{CONFIG_PATH}?dry_run=1", f"{CONFIG_PATH}?dry_run=true"):
                    path = self.path
                    self.path = f"{CONFIG_PATH}?dry_run=true"
                    try:
                        return fake_handler.do_POST(self)
                    finally:
                        self.path = path
                if self.path == CONFIG_PATH:
                    with barrier.fleet.lock:
                        barrier.fleet.device_writes += 1
                        barrier.write_in_flight.set()
                    barrier.hold()
                    return fake_handler.do_POST(self)
                return super().do_POST()

            def do_GET(self):
                if self.path == CONFIG_PATH:
                    return fake_handler.do_GET(self)
                return super().do_GET()

        def with_poll_barrier(base):
            class PollHandler(base):
                def reply(self, body, *, cookie=None):
                    hold = False
                    url = urlsplit(self.path)
                    if url.path == "/cgi.lua/status":
                        with barrier.fleet.lock:
                            hold = barrier.watch_polls.is_set()
                            if hold:
                                barrier.watch_polls.clear()
                                barrier.poll_in_flight.set()
                    if hold:
                        barrier.hold()
                    super().reply(body, cookie=cookie)

            return PollHandler

        return {
            ip: WriteHandler if ip == self.write_ip else with_poll_barrier(base)
            for ip, base in handlers.items()
        }


def submit(client, device_id, *, ntp="192.0.2.1"):
    return client.post(
        "/api/config-jobs",
        json={"device_id": device_id, "changes": {"ntp": ntp}},
        timeout=10,
    )


def admit(client, device_id, ntp):
    draft = {
        "scope": {"level": "ap", "id": str(device_id)},
        "apply_method": "read-modify-write",
        "standard": {"ntp": ntp},
    }
    preview = client.post("/api/config-jobs/preview", json=draft, timeout=10)
    assert preview.status_code == 200, preview.text
    assert preview.json()["change_class"] == "Safe", preview.json()
    response = client.post(
        "/api/config-jobs/approve",
        headers={"Idempotency-Key": f"stop-under-load-{device_id}-{ntp}"},
        json={"draft": draft, "proof": preview.json()["proof"]},
        timeout=10,
    )
    assert response.status_code == 202, response.text
    job_id = response.json()["job_id"]
    assert job_id
    return job_id


def probe_target(target):
    command = shlex.split(os.environ.get("ACCEPTANCE_TACHYON_NTP_COMMAND", ""))
    if not command:
        cargo_target = Path(os.environ.get("CARGO_TARGET_DIR", "target"))
        if not cargo_target.is_absolute():
            cargo_target = REPO / "rust" / cargo_target
        executable = cargo_target / "debug" / "examples" / "tachyon_ntp_probe"
        if not executable.exists():
            subprocess.run(
                ["cargo", "build", "--locked", "--example", "tachyon_ntp_probe"],
                cwd=REPO / "rust", check=True, timeout=300,
            )
        command = [str(executable)]
    return replace(target, start_command=[*command, "--serve", "--poll"])


def job_state(client, job_id):
    return json_response(client.get(f"/api/config-jobs/{job_id}", timeout=10))["state"]


def wait_for_jobs(client, *job_ids):
    pending = set(job_ids)
    deadline = time.monotonic() + 30
    while pending:
        pending = {job_id for job_id in pending if job_state(client, job_id) not in SETTLED_STATES}
        assert not pending or time.monotonic() < deadline, f"Jobs did not settle: {pending}"
        if pending:
            time.sleep(0.1)


def submit_refusals(manager, client, targets):
    def status(device_id):
        with manager.client(cookies=client.cookies) as worker:
            return submit(worker, device_id).status_code

    with ThreadPoolExecutor(max_workers=8) as pool:
        responses = list(pool.map(status, targets))
    assert responses == [409] * len(targets)


def audit_rows(client):
    return json_response(client.get("/api/audit", params={"limit": AUDIT_LIMIT}, timeout=10))["items"]


def kill_manager(process):
    os.killpg(process.pid, signal.SIGKILL)
    assert process.wait(timeout=5) == -signal.SIGKILL, "Manager must exit from SIGKILL"


def make_poll_due(database_path, ip=None):
    with sqlite3.connect(database_path) as database:
        if ip is None:
            updated = database.execute(
                "UPDATE devices SET next_poll_at=0, poll_revision=poll_revision+1"
            ).rowcount
        else:
            updated = database.execute(
                "UPDATE devices SET next_poll_at=0, poll_revision=poll_revision+1 WHERE ip=?",
                (ip,),
            ).rowcount
        database.commit()
        assert updated > 0, f"Could not schedule a fresh health poll for {ip or 'the fleet'}"


def check_audit(client, fleet, active_target, refused_targets, *, recovery):
    rows = audit_rows(client)
    audit_ids = [row["id"] for row in rows]
    assert audit_ids == sorted(set(audit_ids), reverse=True), "Audit must return the newest rows first"
    stop, = [row for row in rows if row["action"] == "stop" and row["result"] == "accepted"]
    assert stop["actor"] == "admin"
    starts = [row for row in rows if row["action"] == "write" and row["result"] == "started"]
    permits = [row for row in starts if row["id"] > stop["id"]]
    with fleet.lock:
        device_writes = fleet.device_writes
    record({
        "devices": len(fleet.ips),
        "stop_recovery": recovery,
        "write_attempts_after_stop": len(refused_targets),
        "new_write_permits_after_stop": len(permits),
        "device_writes": device_writes,
    })
    assert not permits
    assert [str(row["target_id"]) for row in starts] == [active_target]
    assert device_writes == 1, "Only the write started before Stop may reach the fake"
    results = [
        row for row in rows if row["id"] > stop["id"] and row["action"] == "write"
        and row["result"] == "result"
        and str(row.get("target_id", row.get("target_device_id"))) == active_target
    ]
    assert results, "The write already in flight must record its result"
    refusals = Counter(
        (str(row.get("target_device_id")), row["actor"]) for row in rows
        if row["id"] > stop["id"] and row["action"] == "write"
        and row["result"] == "refused" and str(row.get("target_device_id")) != active_target
    )
    assert refusals == Counter((target, "admin") for target in refused_targets)
    return stop["id"], results


def stop_manager(client, target_name, fleet, reason):
    response = client.post("/api/config/stop", json={"reason": reason}, timeout=10)
    if target_name == "python" and response.status_code == 404:
        record({"devices": len(fleet.ips), "stop_http": 404, "new_write_permits_after_stop": None})
        raise StopUnavailable
    assert json_response(response)["stopped"] is True


def run_stop_contract(
    target,
    admin_password,
    monkeypatch,
    recover_through_restart,
    *,
    fleet_size=2_000,
    refusal_count=32,
    device_ips=None,
    write_wait_seconds=30,
):
    fleet = Fleet(fleet_size)
    if device_ips is not None:
        fleet.ips = tuple(device_ips)
        fleet.ip_set = set(fleet.ips)
        fleet.sites = {ip: f"Stop test site {index}" for index, ip in enumerate(fleet.ips)}
    barrier = DeviceBarrier(fleet)
    reason = "Load gate Stop"
    stop_id = None
    monkeypatch.setattr(server, "CONNECTION_TIMEOUT", 60)
    manager_target = probe_target(target) if target.name == "rust" else target
    with serve_fake_devices(barrier.handlers()):
        try:
            if target.name == "rust":
                # Seed and verify devices before starting the probe server.
                with target.start(fake_device_ips=fleet.ips) as setup_manager, setup_manager.client() as setup_client:
                    complete_setup(setup_client, admin_password)
                    login(setup_client, "admin", admin_password)
                    fleet.seed(setup_client, target_name="rust", db_path=target.db_path, seed_firmware=True)
                    now = datetime.now(UTC)
                    schedule = setup_client.put("/api/settings", json={
                        "schedule_enabled": "true", "timezone": "UTC",
                        "schedule_days": "mon,tue,wed,thu,fri,sat,sun",
                        "schedule_start_hour": str((now.hour - 1) % 24),
                        "schedule_end_hour": str((now.hour + 2) % 24),
                        "firmware_window_ramp_minutes": "[120]",
                    })
                    assert schedule.status_code == 200, schedule.text
                    assert fleet.health_started.wait(30), "Fleet did not start polling"
                    aps = all_aps(setup_client)
                    assert {ap["ip"] for ap in aps} == fleet.ip_set
                    active_target = str(next(ap["id"] for ap in aps if ap["ip"] == barrier.write_ip))
                    poll_target = str(next(ap["id"] for ap in aps if ap["ip"] == barrier.poll_ip))
                    targets = [str(ap["id"]) for ap in aps if ap["ip"] != barrier.write_ip][:32]
                    if len(targets) < refusal_count:
                        targets.extend(f"refused-{index}" for index in range(refusal_count - len(targets)))
                    ready_by = time.monotonic() + 30
                    while True:
                        current = json_response(setup_client.get("/api/aps", params={"limit": 500}, timeout=10))["aps"]
                        active_ap = next(ap for ap in current if str(ap["id"]) == active_target)
                        poll_ap = next(ap for ap in current if str(ap["id"]) == poll_target)
                        if active_ap["status"] == "online" and poll_ap["status"] == "online":
                            break
                        assert time.monotonic() < ready_by, "The write and poll targets did not become verified"
                        time.sleep(0.1)
                barrier.watch_polls.set()
                make_poll_due(target.db_path, barrier.poll_ip)
            with (
                monkeypatch.context() as shutdown,
                manager_target.start(fake_device_ips=fleet.ips) as manager,
                manager.client() as client,
            ):
                if target.name != "rust":
                    complete_setup(client, admin_password)
                login(client, "admin", admin_password)
                if target.name == "rust":
                    assert barrier.poll_in_flight.wait(15), (
                        "The concurrent health poll did not start: "
                        + Path(target.work_dir, "manager.log").read_text(errors="replace")[-4000:]
                    )
                if target.name != "rust":
                    fleet.seed(client, target_name=target.name, db_path=target.db_path, seed_firmware=True)
                    now = datetime.now(UTC)
                    schedule = client.put("/api/settings", json={
                        "schedule_enabled": "true", "timezone": "UTC",
                        "schedule_days": "mon,tue,wed,thu,fri,sat,sun",
                        "schedule_start_hour": str((now.hour - 1) % 24),
                        "schedule_end_hour": str((now.hour + 2) % 24),
                        "firmware_window_ramp_minutes": "[120]",
                    })
                    assert schedule.status_code == 200, schedule.text
                    assert fleet.health_started.wait(30), "Fleet did not start polling"
                if target.name == "python" and client.get("/api/config/stop", timeout=10).status_code == 404:
                    stop_manager(client, target.name, fleet, reason)
                    pytest.fail("Stop POST exists but Stop state is unavailable")

                if target.name != "rust":
                    aps = all_aps(client)
                    assert {ap["ip"] for ap in aps} == fleet.ip_set
                    active_target = str(next(ap["id"] for ap in aps if ap["ip"] == barrier.write_ip))
                    targets = [str(ap["id"]) for ap in aps if ap["ip"] != barrier.write_ip][:32]
                    if len(targets) < refusal_count:
                        targets.extend(f"refused-{index}" for index in range(refusal_count - len(targets)))
                    assert len(set(targets[:refusal_count])) == refusal_count
                    ready_by = time.monotonic() + 30
                    while True:
                        current = json_response(client.get("/api/aps", params={"limit": 500}, timeout=10))["aps"]
                        active_ap = next(ap for ap in current if str(ap["id"]) == active_target)
                        if active_ap["status"] == "online":
                            break
                        assert time.monotonic() < ready_by, "The write target did not become verified"
                        time.sleep(0.1)
                first = admit(client, active_target, "192.0.2.1")
                arm_job(client, target.db_path, first, datetime.now(UTC).date().isoformat())
                run_pool = ThreadPoolExecutor(max_workers=1)

                def run_first_job():
                    with manager.client(cookies=client.cookies) as runner:
                        return runner.post(f"/api/config-jobs/{first}/run", timeout=60)

                first_run = run_pool.submit(run_first_job)
                if not barrier.write_in_flight.wait(write_wait_seconds):
                    detail = json_response(client.get(f"/api/config-jobs/{first}", timeout=10))
                    with sqlite3.connect(target.db_path) as database:
                        diagnostic = database.execute(
                            "SELECT j.state, s.state, a.claim_window_ordinal, "
                            "(SELECT count(*) FROM config_write_attempts w WHERE w.job_id=j.id), "
                            "(SELECT count(*) FROM armed_grants g WHERE g.plan_digest=lower(hex(a.intent_digest)) "
                            "AND g.revoked_at IS NULL AND g.expires_at>unixepoch()) "
                            "FROM queue_jobs j JOIN config_job_admission a ON a.job_id=j.id "
                            "LEFT JOIN config_job_stages s ON s.job_id=j.id WHERE j.id=?",
                            (first,),
                        ).fetchone()
                        event = database.execute(
                            "SELECT detail FROM config_stage_events WHERE job_id=? ORDER BY id DESC LIMIT 1",
                            (first,),
                        ).fetchone()
                    manager_log = Path(target.work_dir, "manager.log").read_text(errors="replace")[-4000:]
                    run_result = first_run.result(timeout=1) if first_run.done() else "still running"
                    pytest.fail(f"The first job did not reach the fake: {detail}; run={run_result}; stage={diagnostic}; event={event}; posts={barrier.post_paths}; manager_log={manager_log}")
                if target.name == "rust":
                    assert barrier.poll_in_flight.is_set(), "Health polling must overlap the in-flight write"
                waiting = admit(client, active_target, "192.0.2.2")
                arm_job(client, target.db_path, waiting, datetime.now(UTC).date().isoformat())
                assert waiting != first
                assert job_state(client, waiting) in PENDING_STATES
                if target.name != "rust":
                    barrier.watch_polls.set()
                    assert barrier.poll_in_flight.wait(10), "No health poll overlapped the admitted jobs"
                stop_manager(client, target.name, fleet, reason)
                assert not barrier.expired.is_set(), "Stop must take effect while both requests wait"
                if recover_through_restart:
                    assert job_state(client, first) in {"running", "dispatching"}, (
                        "The first job must be in flight at shutdown"
                    )
                    rows = audit_rows(client)
                    writes = [row for row in rows if row["action"] == "write"]
                    assert [str(row["target_id"]) for row in writes if row["result"] == "started"] == [active_target], (
                        "Only the first job may have a write permit at shutdown"
                    )
                    assert not any(
                        row["result"] == "result"
                        and str(row.get("target", row.get("target_id", row.get("target_device_id"))))
                        == active_target
                        for row in writes
                    ), "The first job must have no write result at shutdown"
                    shutdown.setattr(target_harness, "_stop_process", kill_manager)
                else:
                    barrier.release.set()
                    run_response = first_run.result(timeout=20)
                    assert run_response.status_code == 200, run_response.text
                    first_batch = targets[:(refusal_count + 1) // 2]
                    submit_refusals(manager, client, first_batch)
                    wait_for_jobs(client, first, waiting)
                    stop_id, _ = check_audit(client, fleet, active_target, first_batch, recovery="release")
            if recover_through_restart:
                exited_at = datetime.now(UTC)
                run_pool.shutdown(wait=False, cancel_futures=True)
                manager_target.start_command.append("--recover")
        finally:
            barrier.release.set()

        assert not barrier.expired.is_set(), "The test must control when the device replies"
        if recover_through_restart:
            # Allow for audit timestamps with one-second resolution.
            time.sleep(1)
        fleet.health_started.clear()
        if target.name == "rust":
            make_poll_due(target.db_path)
        with manager_target.start(fake_device_ips=fleet.ips) as manager, manager.client() as client:
            login(client, "admin", admin_password)
            state = json_response(client.get("/api/config/stop", timeout=10))
            assert state["stopped"] is True
            assert state["reason"] == reason
            assert fleet.health_started.wait(30), "Fleet did not resume polling after restart"

            if recover_through_restart:
                submit_refusals(manager, client, targets[:(refusal_count + 1) // 2])
            submit_refusals(manager, client, targets[(refusal_count + 1) // 2:refusal_count])
            wait_for_jobs(client, first, waiting)
            recovery = "in_flight_restart" if recover_through_restart else "restart_after_release"
            restarted_stop_id, results = check_audit(
                client, fleet, active_target, targets[:refusal_count], recovery=recovery
            )
            if recover_through_restart:
                first_results = [row for row in results if row.get("job_id") == first]
                assert len(first_results) == 1, "The first job must have one write result"
                recorded_at = datetime.fromtimestamp(first_results[0]["timestamp"], UTC)
                assert recorded_at > exited_at, "The first job's write result must follow the confirmed exit"
            if stop_id is not None:
                assert restarted_stop_id == stop_id


@pytest.mark.parametrize("recover_through_restart", [False, True], ids=["release", "restart"])
@pytest.mark.known_bug(
    reason="Python has no global config Stop or write-permit audit API.",
    issue=STOP_ISSUE,
    raises=StopUnavailable,
)
def test_no_new_write_permits_after_stop(target, admin_password, monkeypatch, recover_through_restart):
    run_stop_contract(target, admin_password, monkeypatch, recover_through_restart)
