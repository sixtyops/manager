import importlib.util
import json
from pathlib import Path
import subprocess
import sys
from urllib.parse import parse_qs

import pytest

MODULE = Path(__file__).parents[1] / "scripts/bench/lab_update.py"
sys.path.insert(0, str(MODULE.parent))
spec = importlib.util.spec_from_file_location("lab_update", MODULE)
lab_update = importlib.util.module_from_spec(spec)
spec.loader.exec_module(lab_update)


class FakeSession:
    def __init__(self, states, cpe_ips=("192.0.2.45",), cpe_parent="192.0.2.44"):
        self.states = iter(states)
        self.calls = []
        self.job_ips = {}
        self.next_job = 0
        self.aps = [{"ip": "192.0.2.44", "role": "ap"}]
        self.switches = []
        self.cpes = [{"ip": ip, "ap_ip": cpe_parent, "role": "cpe"} for ip in cpe_ips]
        self.active_jobs = []
        self.active_jobs_error = None
        self.submission_error = None

    def send(self, method, path, **kwargs):
        self.calls.append((method, path, kwargs))
        if self.submission_error is not None:
            raise self.submission_error
        ip = parse_qs(kwargs["body"])["ip"][0]
        job_id = f"{self.next_job:08x}"
        self.next_job += 1
        self.job_ips[job_id] = ip
        return json.dumps({"job_id": job_id, "device_count": 1}).encode()

    def json(self, method, path):
        self.calls.append((method, path, {}))
        if path == "/api/aps":
            return {"aps": self.aps}
        if path == "/api/switches":
            return {"switches": self.switches}
        if path == "/api/cpes":
            return {"cpes": self.cpes}
        if path == "/api/active-jobs":
            if self.active_jobs_error is not None:
                raise self.active_jobs_error
            return {"jobs": self.active_jobs}
        job_id = path.rsplit("/", 1)[1]
        state = next(self.states)
        if isinstance(state, BaseException):
            raise state
        if isinstance(state, str):
            state = {"status": state}
        if state["status"] == "completed" and "devices" not in state:
            role = "ap" if self.job_ips[job_id] == "192.0.2.44" else "cpe"
            state = {**state, "cancelled": False,
                     "devices": {self.job_ips[job_id]: _device(self.job_ips[job_id], "success", role)},
                     "ap_cpe_map": {"192.0.2.44": [self.job_ips[job_id]]
                                    if self.job_ips[job_id] != "192.0.2.44" else []}}
        return state


def _device(ip, status, role="ap", parent_ap=None):
    return {"ip": ip, "status": status, "old_version": "1.0.0", "new_version": "2.0.0",
            "error": None, "progress_message": "", "role": role, "parent_ap": parent_ap,
            "active_bank": 2, "bank1_version": "2.0.0", "bank2_version": "1.0.0",
            "stage_history": [], "smoke_warnings": None, "smoke_checks": None}


def run_lane(session, **kwargs):
    kwargs.setdefault("username", "synthetic-user")
    kwargs.setdefault("password", "synthetic-password")
    kwargs.setdefault("approved_cpe_ips", kwargs.get("cpe_ips", []))
    kwargs.setdefault("require_lock", lambda: None)
    kwargs.setdefault("readback", lambda **_: True)
    kwargs.setdefault("pre_read", lambda **_: {"active_bank": 1})
    return lab_update.run(session=session, **kwargs)


def test_update_posts_once_to_configured_ap_and_prints_no_secrets(capsys):
    ap_ip = "192.0.2.44"
    session = FakeSession(["pending", "completed"])

    assert run_lane(session=session, ap_ip=ap_ip, cpe_ips=["192.0.2.45"], target="ap", firmware_file="release.bin",
                          bank_mode="one", sleep=lambda _: None) is True

    posts = [call for call in session.calls if call[0] == "POST" and call[1] == "/api/update-device"]
    assert len(posts) == 1
    assert parse_qs(posts[0][2]["body"]) == {"ip": [ap_ip], "firmware_file": ["release.bin"], "bank_mode": ["one"]}
    output = capsys.readouterr().out
    assert "lab-update: PASS" in output
    assert ap_ip not in output
    assert "secret" not in output


@pytest.mark.parametrize("filename", ["../bad.bin", "sub\\bad.bin", "bad.zip"])
def test_bad_filename_is_refused_before_post(filename):
    session = FakeSession([])

    with pytest.raises(lab_update.ClientError):
        run_lane(session=session, ap_ip="192.0.2.44", cpe_ips=["192.0.2.45"], target="ap", firmware_file=filename,
                       bank_mode="one")

    assert not session.calls


def test_update_times_out_keeps_lock_for_running_job(monkeypatch):
    monkeypatch.setattr(lab_update, "MAX_WAIT", 30)
    session = FakeSession(["pending"] * 121)
    now = [0]

    def sleep(seconds):
        now[0] += seconds

    with pytest.raises(lab_update.JobStillRunning, match="job still running"):
        run_lane(session=session, ap_ip="192.0.2.44", cpe_ips=["192.0.2.45"], target="ap",
                 firmware_file="release.bin", bank_mode="one", sleep=sleep,
                 clock=lambda: now[0])


def test_active_manager_job_blocks_write():
    session = FakeSession([])
    session.active_jobs = [{"job_id": "another-job", "status": "running"}]

    assert not run_lane(session=session, ap_ip="192.0.2.44", cpe_ips=["192.0.2.45"],
                        target="ap", firmware_file="release.bin", bank_mode="one")
    assert not [call for call in session.calls if call[0] == "POST"]


def test_active_jobs_api_error_blocks_write():
    session = FakeSession([])
    session.active_jobs_error = lab_update.ClientError("offline")

    assert not run_lane(session=session, ap_ip="192.0.2.44", cpe_ips=["192.0.2.45"],
                        target="ap", firmware_file="release.bin", bank_mode="one")
    assert not [call for call in session.calls if call[0] == "POST"]


def test_disconnect_during_submission_blocks_further_writes():
    session = FakeSession([])
    session.submission_error = TimeoutError("connection dropped")

    with pytest.raises(lab_update.SubmissionStateUnknown,
                       match="submission state unknown; check Manager dev jobs before the next run"):
        run_lane(session=session, ap_ip="192.0.2.44", cpe_ips=["192.0.2.45"],
                 target="both", firmware_file="release.bin", bank_mode="one")
    posts = [call for call in session.calls if call[0] == "POST"]
    assert len(posts) == 1


def test_second_run_after_lost_session_refuses_active_job():
    first = FakeSession([])
    first.submission_error = TimeoutError("connection dropped")
    with pytest.raises(lab_update.SubmissionStateUnknown):
        run_lane(session=first, ap_ip="192.0.2.44", cpe_ips=["192.0.2.45"],
                 target="ap", firmware_file="release.bin", bank_mode="one")

    second = FakeSession([])
    second.active_jobs = [{"job_id": "first-job", "status": "running"}]
    assert not run_lane(session=second, ap_ip="192.0.2.44", cpe_ips=["192.0.2.45"],
                        target="ap", firmware_file="release.bin", bank_mode="one")
    assert not [call for call in second.calls if call[0] == "POST"]


def test_lost_job_status_response_is_retried_until_terminal(capsys):
    session = FakeSession([TimeoutError(), "completed"])

    assert run_lane(session=session, ap_ip="192.0.2.44", cpe_ips=["192.0.2.45"],
                    target="ap", firmware_file="release.bin", bank_mode="one",
                    sleep=lambda _: None)
    output = capsys.readouterr().out
    assert "status=unavailable" in output
    assert "status=completed" in output


def test_both_updates_ap_then_only_reported_cpes(capsys):
    ap_ip = "192.0.2.44"
    cpe_ips = ["192.0.2.45", "192.0.2.46"]
    outside_ip = "192.0.2.99"
    session = FakeSession([
        {"status": "completed", "cancelled": False,
         "devices": {ap_ip: _device(ap_ip, "success"),
                     cpe_ips[0]: _device(cpe_ips[0], "success", "cpe", ap_ip),
                     cpe_ips[1]: _device(cpe_ips[1], "skipped", "cpe", ap_ip)},
         "ap_cpe_map": {ap_ip: cpe_ips}},
        {"status": "completed", "cancelled": False,
         "devices": {cpe_ips[1]: _device(cpe_ips[1], "success", "cpe", ap_ip)},
         "ap_cpe_map": {ap_ip: [cpe_ips[1]]}},
    ], cpe_ips=cpe_ips)

    assert run_lane(session=session, ap_ip=ap_ip, cpe_ips=cpe_ips, target="both",
                          firmware_file="release.bin", bank_mode="one",
                          sleep=lambda _: None) is True

    posted = [parse_qs(call[2]["body"])["ip"][0] for call in session.calls
              if call[0] == "POST" and call[1] == "/api/update-device"]
    assert posted == [ap_ip, cpe_ips[1]]
    assert outside_ip not in posted


@pytest.mark.parametrize("cpe_ips", [[], ["192.0.2.1", "192.0.2.2", "192.0.2.3"]])
def test_cpe_target_refuses_invalid_connected_count(cpe_ips):
    with pytest.raises(lab_update.ClientError):
        lab_update.select_targets("192.0.2.44", cpe_ips, "cpe")


def test_completed_job_rejects_outside_device_without_printing_ip(capsys):
    ap_ip, cpe_ip, outside_ip = "192.0.2.44", "192.0.2.45", "192.0.2.99"
    session = FakeSession([{"status": "completed", "cancelled": False,
                            "devices": {ap_ip: _device(ap_ip, "success"),
                                        cpe_ip: _device(cpe_ip, "success", "cpe", ap_ip),
                                        outside_ip: _device(outside_ip, "success", "cpe", ap_ip)},
                            "ap_cpe_map": {ap_ip: [cpe_ip, outside_ip]}}])

    assert not run_lane(session=session, ap_ip=ap_ip, cpe_ips=[cpe_ip], target="both",
                              firmware_file="release.bin", bank_mode="one",
                              sleep=lambda _: None)
    assert outside_ip not in capsys.readouterr().out
    assert len([call for call in session.calls if call[0] == "POST"]) == 1


def test_invalid_job_status_keeps_polling_until_lock_deadline(monkeypatch):
    monkeypatch.setattr(lab_update, "MAX_WAIT", 30)
    now = [0]
    session = FakeSession(["failed"])
    sleeps = []

    def sleep(seconds):
        sleeps.append(seconds)
        now[0] += seconds

    with pytest.raises(lab_update.JobStillRunning, match="job still running"):
        run_lane(session=session, ap_ip="192.0.2.44", cpe_ips=["192.0.2.45"],
                 target="ap", firmware_file="release.bin", bank_mode="one",
                 sleep=sleep, clock=lambda: now[0])
    assert sleeps
    assert len([call for call in session.calls if call[0] == "GET" and call[1].startswith("/api/job/")]) > 1


@pytest.mark.parametrize("target", ["ap", "cpe"])
def test_empty_approval_refuses_clients_before_inventory_or_post(target):
    session = FakeSession(["completed"])
    pre_reads = []

    assert not run_lane(session=session, ap_ip="192.0.2.44", cpe_ips=["192.0.2.45"],
                        target=target, firmware_file="release.bin", bank_mode="one",
                        approved_cpe_ips=[], pre_read=lambda **kwargs: pre_reads.append(kwargs))
    assert session.calls == []
    assert pre_reads == []


def test_approved_clients_must_exactly_match_live_ap_peers():
    session = FakeSession(["completed"])

    assert not run_lane(session=session, ap_ip="192.0.2.44", cpe_ips=["192.0.2.45"],
                        target="ap", firmware_file="release.bin", bank_mode="one",
                        approved_cpe_ips=["192.0.2.45", "192.0.2.46"])
    assert session.calls == []


def test_manager_cpe_inventory_extra_refuses_before_any_post():
    session = FakeSession(["completed"])
    session.cpes.append({"ip": "192.0.2.46", "ap_ip": "192.0.2.44", "role": "cpe"})

    assert not run_lane(session=session, ap_ip="192.0.2.44", cpe_ips=["192.0.2.45"],
                        target="ap", firmware_file="release.bin", bank_mode="one")
    assert not [call for call in session.calls if call[0] == "POST"]


def test_ap_job_map_cannot_add_an_unapproved_cpe():
    ap_ip, cpe_ip, extra_ip = "192.0.2.44", "192.0.2.45", "192.0.2.99"
    session = FakeSession([{"status": "completed", "cancelled": False,
                            "devices": {ap_ip: _device(ap_ip, "success"),
                                        extra_ip: _device(extra_ip, "success", "cpe", ap_ip)},
                            "ap_cpe_map": {ap_ip: [cpe_ip, extra_ip]}}])

    assert not run_lane(session=session, ap_ip=ap_ip, cpe_ips=[cpe_ip], target="ap",
                        firmware_file="release.bin", bank_mode="one")
    assert len([call for call in session.calls if call[0] == "POST"]) == 1


def test_readback_takes_two_matching_samples(monkeypatch):
    ap_ip = "192.0.2.44"
    sample = {"firmware_version": "1.2.3", "active_bank": 1,
              "bank1_version": "1.2.3", "bank2_version": "1.2.2",
              "connected_count": 1, "config_sections": ("network", "radio")}
    reads = []

    async def read_ap(*args):
        reads.append(args)
        return sample

    monkeypatch.setattr(lab_update, "_read_ap_snapshot", read_ap)
    assert lab_update.readback_twice(session=FakeSession([]), ip=ap_ip, ap_ip=ap_ip,
                                    cpe_ips=["192.0.2.45"], username="user", password="pass",
                                    expected={"firmware_version": "1.2.3", "active_bank": 1})
    assert len(reads) == 2


def test_matching_but_stale_readbacks_fail_against_job_result(monkeypatch):
    ap_ip = "192.0.2.44"
    session = FakeSession([{"status": "completed", "cancelled": False,
                            "devices": {ap_ip: {**_device(ap_ip, "success"), "active_bank": None}},
                            "ap_cpe_map": {ap_ip: []}}])
    stale = {"firmware_version": "1.9.0", "active_bank": 1,
             "bank1_version": "1.9.0", "bank2_version": "1.8.0",
             "connected_count": 1, "config_sections": ("network",)}
    snapshots = []

    def read_snapshot(**kwargs):
        snapshots.append(kwargs["ip"])
        return stale

    monkeypatch.setattr(lab_update, "read_device_snapshot", read_snapshot)
    assert not run_lane(session=session, ap_ip=ap_ip, cpe_ips=["192.0.2.45"],
                        target="ap", firmware_file="release.bin", bank_mode="one",
                        readback=lab_update.readback_twice,
                        pre_read=lambda **_: {"active_bank": 1})
    assert snapshots == [ap_ip, ap_ip]


def test_cpe_readback_uses_live_device_twice(monkeypatch):
    ap_ip, cpe_ip = "192.0.2.44", "192.0.2.45"
    sample = {"firmware_version": "1.2.3", "active_bank": 1,
              "bank1_version": "1.2.3", "bank2_version": "1.2.2",
              "connected_count": 1, "config_sections": ("network",)}

    async def read_ap(*args):
        return sample

    cpe_reads = []

    async def read_cpe(*args):
        cpe_reads.append(args)
        return {"firmware_version": "1.2.3", "active_bank": 1,
                "bank1_version": "1.2.3", "bank2_version": "1.2.2",
                "config_sections": ("cpe",)}

    monkeypatch.setattr(lab_update, "_read_ap_snapshot", read_ap)
    monkeypatch.setattr(lab_update, "_read_cpe_snapshot", read_cpe)
    session = FakeSession([], cpe_ips=[cpe_ip])
    session.cpes[0].update({"firmware_version": "1.2.3", "active_bank": 1,
                            "bank1_version": "1.2.3", "bank2_version": "1.2.2"})
    assert lab_update.readback_twice(session=session, ip=cpe_ip, ap_ip=ap_ip,
                                    cpe_ips=[cpe_ip], username="user", password="pass",
                                    expected={"firmware_version": "1.2.3", "active_bank": 1})
    assert len(cpe_reads) == 2
    assert not session.calls


def test_cached_cpe_success_does_not_hide_failed_live_read(monkeypatch):
    ap_ip, cpe_ip = "192.0.2.44", "192.0.2.45"
    sample = {"firmware_version": "1.2.3", "active_bank": 1,
              "bank1_version": "1.2.3", "bank2_version": "1.2.2",
              "connected_count": 1, "config_sections": ("network",)}

    async def read_ap(*args):
        return sample

    async def read_cpe(*args):
        raise lab_update.ClientError("offline")

    monkeypatch.setattr(lab_update, "_read_ap_snapshot", read_ap)
    monkeypatch.setattr(lab_update, "_read_cpe_snapshot", read_cpe)
    session = FakeSession([], cpe_ips=[cpe_ip])
    session.cpes[0].update({"firmware_version": "2.0.0", "active_bank": 2,
                            "bank1_version": "2.0.0", "bank2_version": "1.0.0"})

    assert not lab_update.readback_twice(session=session, ip=cpe_ip, ap_ip=ap_ip,
                                         cpe_ips=[cpe_ip], username="user", password="pass",
                                         expected={"firmware_version": "2.0.0", "active_bank": 2})


def test_update_refuses_both_bank_mode_before_post():
    session = FakeSession([])

    assert not run_lane(session=session, ap_ip="192.0.2.44", cpe_ips=["192.0.2.45"],
                        target="ap", firmware_file="release.bin", bank_mode="both")
    assert not [call for call in session.calls if call[0] == "POST"]


def test_completed_cancelled_job_fails(capsys):
    ap_ip = "192.0.2.44"
    session = FakeSession([{"status": "completed", "cancelled": True,
                            "devices": {ap_ip: _device(ap_ip, "success")},
                            "ap_cpe_map": {}}])

    assert not run_lane(session=session, ap_ip=ap_ip, cpe_ips=["192.0.2.45"],
                              target="ap", firmware_file="release.bin", bank_mode="one",
                              sleep=lambda _: None)
    output = capsys.readouterr().out
    assert "lab-update: FAIL: device status=cancelled" in output
    assert ap_ip not in output


@pytest.mark.parametrize("inventory", [[], [{"ip": "192.0.2.45", "ap_ip": "192.0.2.99", "role": "cpe"}]])
def test_inventory_mismatch_prevents_all_update_posts(inventory):
    session = FakeSession(["completed"])
    session.cpes = inventory

    assert not run_lane(session=session, ap_ip="192.0.2.44", cpe_ips=["192.0.2.45"],
                        target="both", firmware_file="release.bin", bank_mode="one")
    assert not [call for call in session.calls if call[0] == "POST"]


@pytest.mark.parametrize("collection", ["aps", "switches"])
def test_cpe_address_also_listed_as_other_device_prevents_posts(collection):
    cpe_ip = "192.0.2.45"
    session = FakeSession(["completed"])
    getattr(session, collection).append({"ip": cpe_ip, "role": collection[:-1]})

    assert not run_lane(session=session, ap_ip="192.0.2.44", cpe_ips=[cpe_ip],
                        target="cpe", firmware_file="release.bin", bank_mode="one")
    assert not [call for call in session.calls if call[0] == "POST"]


def test_ap_target_requires_ap_inventory_record():
    session = FakeSession(["completed"])
    session.aps = [{"ip": "192.0.2.44", "role": "switch"}]

    assert not run_lane(session=session, ap_ip="192.0.2.44", cpe_ips=["192.0.2.45"],
                        target="ap", firmware_file="release.bin", bank_mode="one")
    assert not [call for call in session.calls if call[0] == "POST"]


def test_failed_readback_prevents_next_device_update():
    ap_ip, cpe_ip = "192.0.2.44", "192.0.2.45"
    session = FakeSession([{"status": "completed", "cancelled": False,
                            "devices": {ap_ip: _device(ap_ip, "success")},
                            "ap_cpe_map": {ap_ip: []}}])

    assert not run_lane(session=session, ap_ip=ap_ip, cpe_ips=[cpe_ip], target="both",
                        firmware_file="release.bin", bank_mode="one",
                        readback=lambda **_: False)
    assert [parse_qs(call[2]["body"])["ip"][0] for call in session.calls
            if call[0] == "POST"] == [ap_ip]


@pytest.mark.parametrize(("drop_during_checks", "loss_mode"), [
    (False, "silent"), (True, "silent"), (True, "wrong"), (True, "eof"),
])
def test_lock_session_loss_prevents_second_device_update(
        monkeypatch, tmp_path, drop_during_checks, loss_mode):
    ap_ip, cpe_ip = "192.0.2.44", "192.0.2.45"
    session = FakeSession(["completed", "completed"])
    original_json = session.json

    loss_marker = tmp_path / "lock-lost"
    echo_program = """
import os
from pathlib import Path
import sys

marker = Path(sys.argv[1])
mode = sys.argv[2]
for line in sys.stdin.buffer:
    if not marker.exists():
        sys.stdout.buffer.write(line)
        sys.stdout.buffer.flush()
    elif mode == "wrong":
        sys.stdout.buffer.write(b"wrong\\n")
        sys.stdout.buffer.flush()
    elif mode == "eof":
        os.close(sys.stdout.fileno())
"""
    with subprocess.Popen([sys.executable, "-c", echo_program, str(loss_marker), loss_mode],
                          stdin=subprocess.PIPE, stdout=subprocess.PIPE) as lock_session:
        def drop_lock():
            loss_marker.touch()

        def readback(**kwargs):
            if not drop_during_checks:
                drop_lock()
            return True

        def get_json(method, path):
            if drop_during_checks and session.next_job == 1 and path == "/api/active-jobs":
                drop_lock()
            return original_json(method, path)

        monkeypatch.setattr(session, "json", get_json)
        with pytest.raises(lab_update.LockSessionLost):
            run_lane(session=session, ap_ip=ap_ip, cpe_ips=[cpe_ip], target="both",
                     firmware_file="release.bin", bank_mode="one", readback=readback,
                     require_lock=lambda: lab_update.require_lock_session(
                         lock_session.stdout.fileno(), lock_session.stdin.fileno(), timeout=1))
        assert lock_session.poll() is None

    assert [parse_qs(call[2]["body"])["ip"][0] for call in session.calls
            if call[:2] == ("POST", "/api/update-device")] == [ap_ip]
