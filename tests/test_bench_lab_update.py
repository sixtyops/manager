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
    def __init__(self, statuses):
        self.statuses = iter(statuses)
        self.calls = []

    def send(self, method, path, **kwargs):
        self.calls.append((method, path, kwargs))
        return json.dumps({"job_id": "deadbeef", "device_count": 1}).encode()

    def json(self, method, path):
        self.calls.append((method, path, {}))
        status = next(self.statuses)
        if status == "completed":
            return {"status": status, "devices": {"192.0.2.44": {"status": "success"}}}
        return {"status": status}


def test_update_posts_once_to_configured_ap_and_prints_no_secrets(capsys):
    ap_ip = "192.0.2.44"
    session = FakeSession(["completed"])

    assert lab_update.run(session=session, ap_ip=ap_ip, firmware_file="release.bin",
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
        lab_update.run(session=session, ap_ip="192.0.2.44", firmware_file=filename,
                       bank_mode="one")

    assert not session.calls


def test_update_times_out_to_fail(capsys):
    session = FakeSession(["running"] * 121)
    now = [0]

    def sleep(seconds):
        now[0] += seconds

    passed = lab_update.run(session=session, ap_ip="192.0.2.44", firmware_file="release.bin",
                            bank_mode="one", sleep=sleep, clock=lambda: now[0])

    assert passed is False
    assert "lab-update: FAIL: timed out" in capsys.readouterr().out
