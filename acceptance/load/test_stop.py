"""Check write admission after Stop while the full fleet is polling."""

import os
import signal
import sys
import time
from collections import Counter
from concurrent.futures import ThreadPoolExecutor
from datetime import UTC, datetime
from threading import Event
from urllib.parse import parse_qs, urlsplit

import pytest

from acceptance import target as target_harness
from acceptance.auth import complete_setup, login
from acceptance.fakes import serve_fake_devices, server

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
PENDING_STATES = {"queued", "running"}
SETTLED_STATES = {"completed", "failed", "cancelled", "refused", "held"}


class StopUnavailable(Exception):
    pass


class DeviceBarrier:
    def __init__(self, fleet):
        self.fleet = fleet
        self.write_ip = fleet.ips[0]
        self.poll_ip = fleet.ips[100]
        self.write_in_flight = Event()
        self.watch_polls = Event()
        self.poll_in_flight = Event()
        self.release = Event()
        self.expired = Event()

    def hold(self):
        if not self.release.wait(45):
            self.expired.set()

    def handlers(self):
        handlers = self.fleet.handlers()
        barrier = self
        write_base = handlers[self.write_ip]

        class WriteHandler(write_base):
            def do_POST(self):
                if self.path != CONFIG_PATH:
                    return super().do_POST()
                config = self.rfile.read(int(self.headers["Content-Length"]))
                with barrier.fleet.lock:
                    barrier.fleet.device_writes += 1
                    self.replies[CONFIG_PATH, ""] = config
                    barrier.write_in_flight.set()
                barrier.hold()
                self.reply(b'{"success":true}')

        def with_poll_barrier(base, ip):
            class PollHandler(base):
                def reply(self, body, *, cookie=None):
                    hold = False
                    url = urlsplit(self.path)
                    if (
                        ip == barrier.poll_ip
                        and url.path == "/cgi.lua/status"
                        and parse_qs(url.query).get("type") == ["wireless,zones"]
                    ):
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
            ip: WriteHandler if ip == self.write_ip else with_poll_barrier(base, ip)
            for ip, base in handlers.items()
        }


def submit(client, device_id, *, ntp="192.0.2.1"):
    return client.post(
        "/api/config-jobs",
        json={"device_id": device_id, "changes": {"ntp": ntp}},
        timeout=10,
    )


def admit(client, device_id, ntp):
    response = submit(client, device_id, ntp=ntp)
    assert response.status_code == 202, "Manager must admit the job before Stop"
    job_id = response.json()["job_id"]
    assert job_id
    return job_id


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


def check_audit(client, fleet, active_target, refused_targets, *, recovery):
    rows = audit_rows(client)
    audit_ids = [row["id"] for row in rows]
    assert audit_ids == sorted(set(audit_ids), reverse=True), "Audit must return the newest rows first"
    stop, = [row for row in rows if row["action"] == "stop" and row["result"] == "accepted"]
    assert stop["actor"] == "admin"
    starts = [row for row in rows if row["action"] == "write" and row["result"] == "start"]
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
    assert [str(row["target"]) for row in starts] == [active_target]
    assert device_writes == 1, "Only the write started before Stop may reach the fake"
    results = [
        row for row in rows if row["id"] > stop["id"] and row["action"] == "write"
        and row["result"] == "result" and str(row["target"]) == active_target
    ]
    assert results, "The write already in flight must record its result"
    refusals = Counter(
        (str(row["target"]), row["actor"]) for row in rows
        if row["id"] > stop["id"] and row["action"] == "write"
        and row["result"] == "refused" and str(row["target"]) != active_target
    )
    assert refusals == Counter((target, "admin") for target in refused_targets)
    return stop["id"], results


def stop_manager(client, target_name, fleet, reason):
    response = client.post("/api/config/stop", json={"reason": reason}, timeout=10)
    if target_name == "python" and response.status_code == 404:
        record({"devices": len(fleet.ips), "stop_http": 404, "new_write_permits_after_stop": None})
        raise StopUnavailable
    assert json_response(response)["stopped"] is True


@pytest.mark.parametrize("recover_through_restart", [False, True], ids=["release", "restart"])
@pytest.mark.known_bug(
    reason="Python has no global config Stop or write-permit audit API.",
    issue=STOP_ISSUE,
    raises=StopUnavailable,
)
def test_no_new_write_permits_after_stop(target, admin_password, monkeypatch, recover_through_restart):
    fleet = Fleet(2_000)
    barrier = DeviceBarrier(fleet)
    reason = "Load gate Stop"
    stop_id = None
    monkeypatch.setattr(server, "CONNECTION_TIMEOUT", 60)
    with serve_fake_devices(barrier.handlers()):
        try:
            with (
                monkeypatch.context() as shutdown,
                target.start(fake_device_ips=fleet.ips) as manager,
                manager.client() as client,
            ):
                complete_setup(client, admin_password)
                login(client, "admin", admin_password)
                fleet.seed(client, target_name=target.name, db_path=target.db_path)
                if target.name == "rust":
                    now = datetime.now(UTC)
                    settings = json_response(client.put("/api/settings", json={
                        "schedule_enabled": "true",
                        "schedule_days": "mon,tue,wed,thu,fri,sat,sun",
                        "schedule_start_hour": str(now.hour),
                        "schedule_end_hour": str((now.hour + 1) % 24),
                    }))
                    assert settings["success"] is True
                assert fleet.health_started.wait(30), "Fleet did not start polling"
                if target.name == "python" and client.get("/api/config/stop", timeout=10).status_code == 404:
                    stop_manager(client, target.name, fleet, reason)
                    pytest.fail("Stop POST exists but Stop state is unavailable")

                aps = all_aps(client)
                assert {ap["ip"] for ap in aps} == fleet.ip_set
                active_target = str(next(ap["id"] for ap in aps if ap["ip"] == barrier.write_ip))
                targets = [str(ap["id"]) for ap in aps if ap["ip"] != barrier.write_ip][:32]
                assert len(set(targets)) == 32
                ready_by = time.monotonic() + 30
                while True:
                    current = json_response(client.get("/api/aps", params={"limit": 500}, timeout=10))["aps"]
                    active_ap = next(ap for ap in current if str(ap["id"]) == active_target)
                    if active_ap["status"] == "online":
                        break
                    assert time.monotonic() < ready_by, "The write target did not become verified"
                    time.sleep(0.1)
                first = admit(client, active_target, "192.0.2.1")
                if not barrier.write_in_flight.wait(30):
                    detail = json_response(client.get(f"/api/config-jobs/{first}", timeout=10))
                    pytest.fail(f"The first job did not reach the fake: {detail}")
                waiting = admit(client, active_target, "192.0.2.2")
                assert waiting != first
                assert job_state(client, waiting) in PENDING_STATES
                barrier.watch_polls.set()
                assert barrier.poll_in_flight.wait(10), "No health poll overlapped the admitted jobs"
                stop_manager(client, target.name, fleet, reason)
                assert not barrier.expired.is_set(), "Stop must take effect while both requests wait"
                if recover_through_restart:
                    assert job_state(client, first) == "running", "The first job must be in flight at shutdown"
                    rows = audit_rows(client)
                    writes = [row for row in rows if row["action"] == "write"]
                    assert [str(row["target"]) for row in writes if row["result"] == "start"] == [active_target], (
                        "Only the first job may have a write permit at shutdown"
                    )
                    assert not any(
                        row["result"] == "result" and str(row["target"]) == active_target for row in writes
                    ), "The first job must have no write result at shutdown"
                    shutdown.setattr(target_harness, "_stop_process", kill_manager)
                else:
                    barrier.release.set()
                    submit_refusals(manager, client, targets[:16])
                    wait_for_jobs(client, first, waiting)
                    stop_id, _ = check_audit(client, fleet, active_target, targets[:16], recovery="release")
            if recover_through_restart:
                exited_at = datetime.now(UTC)
        finally:
            barrier.release.set()

        assert not barrier.expired.is_set(), "The test must control when the device replies"
        if recover_through_restart:
            # Allow for audit timestamps with one-second resolution.
            time.sleep(1)
        fleet.health_started.clear()
        with target.start(fake_device_ips=fleet.ips) as manager, manager.client() as client:
            login(client, "admin", admin_password)
            state = json_response(client.get("/api/config/stop", timeout=10))
            assert state["stopped"] is True
            assert state["reason"] == reason
            assert fleet.health_started.wait(30), "Fleet did not resume polling after restart"

            if recover_through_restart:
                submit_refusals(manager, client, targets[:16])
            submit_refusals(manager, client, targets[16:])
            wait_for_jobs(client, first, waiting)
            recovery = "in_flight_restart" if recover_through_restart else "restart_after_release"
            restarted_stop_id, results = check_audit(client, fleet, active_target, targets, recovery=recovery)
            if recover_through_restart:
                first_results = [row for row in results if row.get("job_id") == first]
                assert len(first_results) == 1, "The first job must have one write result"
                recorded_at = datetime.fromisoformat(first_results[0]["created_at"])
                if recorded_at.tzinfo is None:
                    recorded_at = recorded_at.replace(tzinfo=UTC)
                assert recorded_at > exited_at, "The first job's write result must follow the confirmed exit"
            if stop_id is not None:
                assert restarted_stop_id == stop_id
