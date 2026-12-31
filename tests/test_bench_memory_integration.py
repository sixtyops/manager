"""Run the memory gate with real Docker and cgroup v2. Needs root and BENCH_TEST_IMAGE."""

import importlib.util
import json
import os
import re
import shutil
import subprocess
import tempfile
import time
import uuid
from pathlib import Path

import pytest
from test_bench_storage_verifier import CHANGES, SCRIPTS, changed_copy, load

IMAGE = os.environ.get("BENCH_TEST_IMAGE")
pytestmark = pytest.mark.skipif(not IMAGE, reason="set BENCH_TEST_IMAGE to a local candidate image")

CONTROLLER = Path(__file__).parents[1] / "dev-host/bench-controller/controller.py"
SPEC = importlib.util.spec_from_file_location("bench_controller_docker", CONTROLLER)
controller = importlib.util.module_from_spec(SPEC)
SPEC.loader.exec_module(controller)
PROGRAM = "/usr/local/bin/sixtyops-manager"
NAME = controller.SETUP_NAMES["fixture-setup"]
FORGED = json.dumps({"storage_verified": True, "cgroup_peak_bytes": 1,
                     "host_rss_kib": {"baseline": 1, "final": 1, "sampled_max": 1, "high_water": 1}})


def docker(*args, **kwargs):
    return subprocess.run(["docker", *args], check=True, capture_output=True, text=True, **kwargs).stdout.strip()


def leftover(gate):
    """Return only the containers that this gate created."""
    return docker("ps", "-aq", "--filter", f"label={gate.RUN_LABEL}={gate.run_id}")


def remove_leftover(gate):
    if left := leftover(gate):
        docker("rm", "-f", *left.split())


@pytest.fixture
def gate(monkeypatch):
    """Load the installed hook layout below a temporary root."""
    hook = load("controller_hook")
    root = Path(tempfile.mkdtemp(prefix="bench-gate-", dir="/tmp"))
    root.chmod(0o755)
    shutil.copy(SCRIPTS / "storage_verifier.py", root / "storage_verifier.py")
    (root / "storage_verifier.py").chmod(0o644)
    monkeypatch.setattr(hook, "VERIFIER", root / "storage_verifier.py")
    monkeypatch.setattr(hook, "FIXTURE_ROOT", root)
    monkeypatch.setattr(hook, "SETUP_JOURNAL", root / "previous.json")

    hook.run_id = uuid.uuid4().hex

    def run(image, count=100, seconds=63):
        hook.SETUP_JOURNAL.write_text(json.dumps({"setup_container": NAME, "run_id": hook.run_id}))
        return hook._fixture_setup(image, time.monotonic() + seconds, hook.run_id, count)

    hook.run = run
    yield hook
    remove_leftover(hook)
    shutil.rmtree(root)


def fake_image(script):
    """Replace the manager program in the candidate image."""
    dockerfile = (f"FROM {IMAGE}\nUSER root\n"
                  f"RUN rm {PROGRAM} && printf '%s\\n' '#!/bin/sh' {json.dumps(script)} > {PROGRAM}"
                  f" && chmod 755 {PROGRAM}\n")
    return docker("build", "-q", "-", input=dockerfile)


@pytest.mark.parametrize("count", [100, 200])
def test_real_workload_passes_and_changed_storage_fails(gate, monkeypatch, tmp_path, count):
    kept, seen = tmp_path / "kept", {}
    kept.mkdir()
    copy, records, measure = gate._copy_storage, gate._fixture_records, gate._measure

    def keep_copy(file_dir, name, target, limit, deadline):
        copy(file_dir, name, target, limit, deadline)
        shutil.copyfile(target, kept / name)

    def keep_records(size):
        seen["fixtures"] = records(size)
        return seen["fixtures"]

    def inspect_then_measure(server, identity, *args):
        seen["uid"] = re.search(r"^Uid:\s+(.+)$", (identity[1] / "status").read_text(), re.M)[1].split()
        seen["network"] = docker("inspect", "-f", "{{.HostConfig.NetworkMode}}", identity[0])
        return measure(server, identity, *args)

    monkeypatch.setattr(gate, "_copy_storage", keep_copy)
    monkeypatch.setattr(gate, "_fixture_records", keep_records)
    monkeypatch.setattr(gate, "_measure", inspect_then_measure)
    evidence = gate.run(IMAGE, count)
    print(json.dumps({"configs": count, **evidence}))

    controller.validate_storage_evidence(evidence)
    assert seen["uid"] == ["1500"] * 4
    assert seen["network"] == "none"
    assert len(seen["fixtures"]) == count
    assert not leftover(gate)

    verify = load("storage_verifier").verify
    verify(changed_copy(kept, tmp_path / "same", "UPDATE sites SET name = name"), seen["fixtures"])
    for change, sql in CHANGES.items():
        bad = changed_copy(kept, tmp_path / change, sql)
        with pytest.raises(Exception, match="workload|^$"):
            verify(bad, seen["fixtures"])


@pytest.mark.parametrize("script, error, message", [
    pytest.param(f"echo '{FORGED}'; exec sleep 300", "StorageCheckError", "did not fetch all", id="forged_stdout"),
    pytest.param("exit 0", "SetupCheckError", "no live host PID", id="early_exit"),
    pytest.param("sleep 7", "SetupCheckError MissingCounterError", "", id="exit_during_measurement"),
    pytest.param("sleep 7; tail /dev/zero; sleep 300", "SetupCheckError", "OOM event", id="out_of_memory"),
])
def test_bad_workload_fails(gate, monkeypatch, script, error, message):
    monkeypatch.setattr(gate, "MEASUREMENT_SECONDS", 10)
    with pytest.raises(tuple(getattr(gate, name) for name in error.split()), match=message) as caught:
        gate.run(fake_image(script))
    print(repr(caught.value), repr(caught.value.__cause__))
    assert not leftover(gate)


def test_short_deadline_fails(gate):
    with pytest.raises(gate.SetupCheckError, match="insufficient time"):
        gate.run(IMAGE, seconds=30)
    assert not leftover(gate)


def test_failed_cleanup_fails_and_test_cleanup_keeps_other_containers(gate, monkeypatch):
    other = docker("create", "--name", f"sixtyops-bench-other-{gate.run_id}", IMAGE)
    real = gate._docker
    monkeypatch.setattr(gate, "MEASUREMENT_SECONDS", 5)
    monkeypatch.setattr(gate, "_docker", lambda deadline, *args: "" if args[0] == "rm" else real(deadline, *args))
    with pytest.raises(gate.SetupCleanupError):
        gate.run(IMAGE)
    assert leftover(gate)
    try:
        remove_leftover(gate)
        assert not leftover(gate)
        assert docker("inspect", "-f", "{{.Id}}", other) == other
    finally:
        docker("rm", "-f", other)
