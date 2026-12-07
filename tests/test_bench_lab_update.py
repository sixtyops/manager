import importlib.util
import json
from pathlib import Path
import sys
from urllib.parse import parse_qs

import pytest

MODULE = Path(__file__).parents[1] / "scripts/bench/lab_update.py"
sys.path.insert(0, str(MODULE.parent))
spec = importlib.util.spec_from_file_location("lab_update", MODULE)
lab_update = importlib.util.module_from_spec(spec)
spec.loader.exec_module(lab_update)


class FakeSession:
    def __init__(self, states):
        self.states = iter(states)
        self.calls = []
        self.job_ips = {}
        self.next_job = 0

    def send(self, method, path, **kwargs):
        self.calls.append((method, path, kwargs))
        ip = parse_qs(kwargs["body"])["ip"][0]
        job_id = f"{self.next_job:08x}"
        self.next_job += 1
        self.job_ips[job_id] = ip
        return json.dumps({"job_id": job_id, "device_count": 1}).encode()

    def json(self, method, path):
        self.calls.append((method, path, {}))
        job_id = path.rsplit("/", 1)[1]
        state = next(self.states)
        if isinstance(state, str):
            state = {"status": state}
        if state["status"] == "completed" and "devices" not in state:
            state = {**state, "cancelled": False,
                     "devices": {self.job_ips[job_id]: _device(self.job_ips[job_id], "success")},
                     "ap_cpe_map": {}}
        return state


def _device(ip, status, role="ap", parent_ap=None):
    return {"ip": ip, "status": status, "old_version": None, "new_version": None,
            "error": None, "progress_message": "", "role": role, "parent_ap": parent_ap,
            "stage_history": [], "smoke_warnings": None, "smoke_checks": None}


def test_update_posts_once_to_configured_ap_and_prints_no_secrets(capsys):
    ap_ip = "192.0.2.44"
    session = FakeSession(["pending", "completed"])

    assert lab_update.run(session=session, ap_ip=ap_ip, cpe_ips=["192.0.2.45"], target="ap", firmware_file="release.bin",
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
        lab_update.run(session=session, ap_ip="192.0.2.44", cpe_ips=["192.0.2.45"], target="ap", firmware_file=filename,
                       bank_mode="one")

    assert not session.calls


def test_update_times_out_to_fail(capsys):
    session = FakeSession(["pending"] * 121)
    now = [0]

    def sleep(seconds):
        now[0] += seconds

    passed = lab_update.run(session=session, ap_ip="192.0.2.44", cpe_ips=["192.0.2.45"], target="ap", firmware_file="release.bin",
                            bank_mode="one", sleep=sleep, clock=lambda: now[0])

    assert passed is False
    assert "lab-update: FAIL: timed out" in capsys.readouterr().out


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
    ])

    assert lab_update.run(session=session, ap_ip=ap_ip, cpe_ips=cpe_ips, target="both",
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

    assert not lab_update.run(session=session, ap_ip=ap_ip, cpe_ips=[cpe_ip], target="both",
                              firmware_file="release.bin", bank_mode="one",
                              sleep=lambda _: None)
    assert outside_ip not in capsys.readouterr().out
    assert len([call for call in session.calls if call[0] == "POST"]) == 1


def test_invalid_job_status_fails_without_waiting(capsys):
    session = FakeSession(["failed", "completed"])
    sleeps = []

    assert not lab_update.run(session=session, ap_ip="192.0.2.44",
                              cpe_ips=["192.0.2.45"], target="ap",
                              firmware_file="release.bin", bank_mode="one",
                              sleep=sleeps.append)
    output = capsys.readouterr().out
    assert "lab-update: FAIL: job status=unknown" in output
    assert sleeps == []
    assert len([call for call in session.calls if call[0] == "GET"]) == 1


def test_completed_cancelled_job_fails(capsys):
    ap_ip = "192.0.2.44"
    session = FakeSession([{"status": "completed", "cancelled": True,
                            "devices": {ap_ip: _device(ap_ip, "success")},
                            "ap_cpe_map": {}}])

    assert not lab_update.run(session=session, ap_ip=ap_ip, cpe_ips=["192.0.2.45"],
                              target="ap", firmware_file="release.bin", bank_mode="one",
                              sleep=lambda _: None)
    output = capsys.readouterr().out
    assert "lab-update: FAIL: device status=cancelled" in output
    assert ap_ip not in output
