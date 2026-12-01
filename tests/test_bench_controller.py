import json
import importlib.util
import subprocess
import sys
from pathlib import Path

import pytest

SPEC = importlib.util.spec_from_file_location(
    "bench_controller", Path(__file__).parents[1] / "dev-host/bench-controller/controller.py"
)
controller = importlib.util.module_from_spec(SPEC)
SPEC.loader.exec_module(controller)


def fake_docker(tmp_path, monkeypatch, fail_start=False, rollback=False):
    log = tmp_path / "docker.log"
    executable = tmp_path / "docker"
    executable.write_text(
        "#!/usr/bin/env python3\n"
        "import json, os, pathlib, sys\n"
        f"log = pathlib.Path({str(log)!r})\n"
        "with log.open('a') as f: f.write(json.dumps(sys.argv[1:]) + '\\n')\n"
        + ("if sys.argv[1:3] == ['inspect', 'sixtyops-dev-rollback']: print('[]')\n"
           if rollback else "if sys.argv[1:3] == ['inspect', 'sixtyops-dev-rollback']: sys.exit(1)\n")
        +
        "if sys.argv[1:3] == ['inspect', 'sixtyops-dev']:\n"
        " print(json.dumps([{'Config': {'Image': 'ghcr.io/sixtyops/manager:v1.4.1-dev10', 'Env': ['PORT=8000']}, 'HostConfig': {'PortBindings': {'8000/tcp': [{'HostIp':'127.0.0.1','HostPort':'8002'}]}, 'Binds': [], 'RestartPolicy': {'Name':'unless-stopped'}}}]))\n"
        + ("if sys.argv[1] == 'start': sys.exit(17)\n" if fail_start else "")
    )
    executable.chmod(0o755)
    monkeypatch.setattr(controller, "DOCKER", str(executable))
    monkeypatch.setattr(controller, "ROOT", tmp_path / "state")
    monkeypatch.setattr(controller, "STATE", tmp_path / "state" / "previous.json")
    monkeypatch.setattr(controller, "LOCK", tmp_path / "lock" / "bench.lock")
    return log


def test_request_validation_is_strict():
    good = {"digest": "sha256:" + "a" * 64, "sha": "b" * 40, "tag": "v1.4.1-dev10"}
    assert controller.validate_request(good) == good
    for bad in (
        {**good, "command": "id"},
        {**good, "digest": "sha256:" + "A" * 64},
        {**good, "sha": "b" * 39},
        {**good, "tag": "latest"},
        {**good, "tag": "v1.4.1-dev10;id"},
    ):
        with pytest.raises(ValueError):
            controller.validate_request(bad)


def test_record_state_writes_durable_previous_config(tmp_path, monkeypatch):
    fake_docker(tmp_path, monkeypatch)
    state = controller.record_state()
    assert state["image"] == "ghcr.io/sixtyops/manager:v1.4.1-dev10"
    assert json.loads(controller.STATE.read_text())["config"]["Env"] == ["PORT=8000"]
    assert controller.STATE.stat().st_mode & 0o777 == 0o600


def test_restore_recreates_previous_image_and_clears_after_health(tmp_path, monkeypatch):
    log = fake_docker(tmp_path, monkeypatch, rollback=True)
    controller.record_state()
    monkeypatch.setattr(controller, "wait_health", lambda: None)
    controller.restore()
    calls = [json.loads(line) for line in log.read_text().splitlines()]
    assert ["rename", "sixtyops-dev-rollback", "sixtyops-dev"] in calls
    assert calls[-1] == ["start", "sixtyops-dev"]
    assert not controller.STATE.exists()


def test_boot_recovery_restores_leftover_state(tmp_path, monkeypatch):
    fake_docker(tmp_path, monkeypatch)
    controller.record_state()
    monkeypatch.setattr(controller, "wait_health", lambda: None)
    monkeypatch.setattr(sys, "argv", ["controller", "--recover"])
    assert controller.main() == 0
    assert not controller.STATE.exists()


def test_failed_restore_keeps_state_and_blocks_next_run(tmp_path, monkeypatch):
    fake_docker(tmp_path, monkeypatch, fail_start=True)
    controller.record_state()
    monkeypatch.setattr(sys, "argv", ["controller", "--recover"])
    with pytest.raises(subprocess.CalledProcessError):
        controller.main()
    assert controller.STATE.exists()
    request = tmp_path / "request.json"
    request.write_text("{}")
    monkeypatch.setattr(sys, "argv", ["controller", str(request)])
    with pytest.raises(RuntimeError, match="restore is incomplete"):
        controller.main()

