from contextlib import contextmanager, nullcontext
from dataclasses import replace
import hashlib
import http.client
import json
import ssl
import subprocess
import sys
from time import monotonic
from urllib.parse import parse_qs

import pytest

from ..fakes import serve_fake_devices
from . import stage
from .dev_bench import DevBench, Radio, encode
from .test_tachyon_selection import CONFIG, DEV_SERIAL, FAKE_IP, recording_handler
from scripts.bench import acceptance_lock, lab_update

BUILDS = ("1.0.0", "1.15.0.55151", "2.0.0")
ARTIFACTS = {build: [f"tna-30x-{build}.bin", "a" * 64] for build in BUILDS}
AP = stage.Device(FAKE_IP, "ap")


@contextmanager
def holder(path):
    script = "from pathlib import Path; from scripts.bench.acceptance_lock import serve; serve(Path(__import__('sys').argv[1]))"
    with subprocess.Popen([sys.executable, "-c", script, str(path)],
                          stdin=subprocess.PIPE, stdout=subprocess.PIPE, bufsize=0) as process:
        try:
            yield process
        finally:
            if process.poll() is None:
                process.kill()


class ManagerFake:
    def __init__(self, handler, writes, preview_targets, *, lose_reply=False):
        self.handler = handler
        self.preview_targets = preview_targets
        self.writes = writes
        self.snapshot = None
        self.lose_reply = lose_reply

    def json(self, method, path):
        if path == "/api/settings":
            return {"settings": {key: False for key in
                                 ("schedule_enabled", "autoupdate_enabled", "config_auto_enforce")}}
        if path == "/api/aps":
            return {"aps": [{"ip": FAKE_IP, "enabled": 1}]}
        if path in ("/api/switches", "/api/cpes", "/api/active-jobs"):
            return {path.split("/")[-1].replace("active-", ""): []}
        if path == f"/api/configs/{FAKE_IP}/poll":
            body = self.handler.replies[CONFIG, ""]
            self.snapshot = {"id": 1, "ip": FAKE_IP, "config_hash": hashlib.sha256(body).hexdigest(),
                             "config_json": json.loads(body)}
            return {"success": True, **self.snapshot}
        if path == f"/api/configs/{FAKE_IP}?limit=1":
            return {"history": [self.snapshot]}
        if path == f"/api/configs/{FAKE_IP}/snapshot/1":
            return self.snapshot
        assert path == "/api/job/1234abcd"
        return {"job_id": "1234abcd", "status": "completed", "completed_at": "offline",
                "cancelled": False, "bank_mode": "one", "ap_cpe_map": {FAKE_IP: []},
                "devices": {FAKE_IP: {"role": "ap", "status": "success"}}}

    def send(self, method, path, *, body, headers):
        assert method == "POST"
        params = parse_qs(body)
        assert params["ip"] == [FAKE_IP]
        assert params["bench_serial"] == [DEV_SERIAL]
        assert params["bank_mode"] == ["one"]
        assert params["bench_firmware_sha256"] == ["a" * 64]
        build, = (version for version, image in ARTIFACTS.items() if image[0] in params["firmware_file"])
        if path == "/api/update-device/bench-preview":
            return encode({"targets": self.preview_targets, "bank_mode": "one", "version": build})
        assert path == "/api/update-device/bench-write"
        self.writes.append(build)
        banks = json.loads(self.handler.replies["/cgi.lua/bootbank", ""])
        banks["backup"]["firmux"] = build
        self.handler.replies["/cgi.lua/bootbank", ""] = encode(
            {"active": banks["backup"], "backup": banks["active"]})
        if self.lose_reply:
            raise lab_update.ClientError("Fake submission response lost")
        return encode({"job_id": "1234abcd", "device_count": 1})


def radio_fixture():
    requests = []
    parent = recording_handler(DEV_SERIAL, requests)
    config = {"system": {"location": "Starting location"}}
    parent.replies[CONFIG, ""] = encode(config)
    writes = []

    class Handler(parent):
        def do_POST(self):
            if self.path == "/cgi.lua/login":
                self.rfile.read(int(self.headers["Content-Length"]))
            if self.path not in (CONFIG, CONFIG + "?dry_run=true"):
                return super().do_POST()
            body = self.rfile.read(int(self.headers["Content-Length"]))
            if self.path == CONFIG:
                writes.append(json.loads(body)["system"]["location"])
                self.replies[CONFIG, ""] = body
            self.reply(b'{"success":true}')

    return Handler, writes


def certificate_fingerprint():
    context = ssl._create_unverified_context()
    connection = http.client.HTTPSConnection(FAKE_IP, context=context, timeout=2)
    try:
        connection.connect()
        return hashlib.sha256(connection.sock.getpeercert(binary_form=True)).hexdigest()
    finally:
        connection.close()


@pytest.mark.parametrize("fault", [None, "child", "missing image", "wrong serial", "unvalidated", "lost reply"])
def test_adapter_uses_exact_ap_plan(tmp_path, fault, monkeypatch):
    handler, config_writes = radio_fixture()
    firmware_writes = []
    journal = tmp_path / "recovery"
    targets = [FAKE_IP, "127.0.0.2"] if fault == "child" else [FAKE_IP]
    images = dict(ARTIFACTS)
    if fault == "missing image":
        del images[BUILDS[1]]
    with serve_fake_devices({FAKE_IP: handler}), holder(journal) as lock:
        assert lock.stdout.readline() == b"ACQUIRED\n"
        radio = Radio(FAKE_IP, "other" if fault == "wrong serial" else DEV_SERIAL,
                      certificate_fingerprint(), "fake-user", "fake-password")
        bench = DevBench(radio, (), images, BUILDS[2], lock.stdout.fileno(), lock.stdin.fileno())
        bench.session = ManagerFake(handler, firmware_writes, targets, lose_reply=fault == "lost reply")
        monkeypatch.setattr(stage, "READ_POLL_SECONDS", 0)
        deadline = monotonic() + 10
        if fault == "unvalidated":
            state = bench.read(AP, deadline=deadline)
            with pytest.raises(stage.Refused, match="no passing dry run"):
                bench.write(stage.Change(AP, "firmware write", state, replace(state, active_bank=2)),
                            deadline=deadline)
        elif fault:
            error, message = {
                "child": (lab_update.ClientError, "differs from the AP plan"),
                "missing image": (stage.Refused, "artifact is missing"),
                "wrong serial": (stage.Refused, "No approved Tachyon AP"),
                "lost reply": (stage.Refused, "Write completion is unknown"),
            }[fault]
            with pytest.raises(error, match=message):
                stage.run(bench, connection=lambda: nullcontext(bench.session))
        else:
            original = bench.read(AP, deadline=deadline)
            stage.run(bench, connection=lambda: nullcontext(bench.session))
            assert bench.read(AP, deadline=deadline) == original
        if fault == "lost reply":
            assert journal.exists()
            assert firmware_writes == [BUILDS[2]]
            assert config_writes == ["Manager dev acceptance", "Starting location"]
            return
        assert not journal.exists()
        assert firmware_writes == ([] if fault else [BUILDS[2], BUILDS[0], BUILDS[1], BUILDS[0]])
        assert config_writes == ([] if fault else ["Manager dev acceptance", "Starting location"])


def test_pending_holder_keeps_record_and_replacement_refuses(tmp_path):
    journal = tmp_path / "recovery"
    with holder(journal) as process:
        assert process.stdout.readline() == b"ACQUIRED\n"
        fds = process.stdout.fileno(), process.stdin.fileno()
        lab_update.require_lock_session(*fds)
        assert acceptance_lock.exchange(*fds, "reserve", {"snapshot": 1})
        process.stdin.close()
        with pytest.raises(subprocess.TimeoutExpired):
            process.wait(timeout=0.1)
    assert json.loads(journal.read_text()) == {"snapshot": 1}
    with holder(journal) as replacement:
        assert replacement.stdout.readline() == b""
        assert replacement.wait(timeout=2) == 0


def test_python_preview_checks_artifact_and_never_submits(target, admin_password):
    from ..auth import complete_setup, login

    handler, writes = radio_fixture()
    filename = "tna-30x-2.0.0-r1.bin"
    artifact = b"offline-firmware"
    fields = {"ip": FAKE_IP, "firmware_file": filename, "bank_mode": "one",
              "bench_serial": DEV_SERIAL, "bench_firmware_sha256": hashlib.sha256(artifact).hexdigest()}
    with (serve_fake_devices({FAKE_IP: handler}), target.start(fake_device_ips=(FAKE_IP,)) as manager,
          manager.client() as client):
        complete_setup(client, admin_password)
        login(client, "admin", admin_password)
        client.put("/api/settings", json={
            "schedule_enabled": "false", "autoupdate_enabled": "false",
            "config_auto_enforce": "false", "timezone": "UTC",
        }).raise_for_status()
        client.post("/api/aps", data={"ip": FAKE_IP, "username": "admin",
                                      "password": "fake-password"}).raise_for_status()
        client.post("/api/upload-firmware", files={"file": (filename, artifact)}).raise_for_status()
        preview = client.post("/api/update-device/bench-preview", data=fields)
        assert preview.status_code == 200, preview.text
        assert preview.json() == {"targets": [FAKE_IP], "version": "2.0.0.1", "bank_mode": "one"}
        changed = {**fields, "bench_firmware_sha256": "f" * 64}
        assert client.post("/api/update-device/bench-write", data=changed).status_code == 409
        assert client.post("/api/update-device/bench-preview", data={**fields, "bank_mode": "both"}).status_code == 409
        assert client.get("/api/active-jobs").json() == {"jobs": []}
    assert writes == []
