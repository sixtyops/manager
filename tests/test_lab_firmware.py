import copy
import importlib
from pathlib import Path

import pytest

ENDPOINTS = [("192.0.2.10", 443), ("192.0.2.11", 443)]
BASELINE = {
    role: {"model": "TNA-302", "serial": role, "firmware": "2.5.0",
           "active_bank": 1, "observed": 0}
    for role in ("cpe", "ap")
}
PLAN = {
    role: {"target_file": f"{role}-2.6.0.bin", "target_version": "2.6.0",
           "baseline_file": f"{role}-2.5.0.bin", "baseline_version": "2.5.0"}
    for role in BASELINE
}
STAGED = {item[key]: "a" * 64 for item in PLAN.values() for key in ("target_file", "baseline_file")}


class Lab:
    def __init__(self, module):
        self.now = 1
        self.state = {"device_observer": {"baseline": copy.deepcopy(BASELINE)}}
        self.saved = copy.deepcopy(self.state)
        self.devices = copy.deepcopy(BASELINE)
        self.writes = []
        self.events = []
        self.issue = None
        self.runner = module.LabFirmwareRunner(
            self, self, self.state, self.save, clock=lambda: self.now, sleep=self.sleep,
        )

    def save(self, state):
        self.saved = copy.deepcopy(state)

    def sleep(self, seconds):
        self.now += seconds

    def start(self, ip, image):
        active = self.saved["lab_firmware"]["active"]
        role = "cpe" if ip == ENDPOINTS[1][0] else "ap"
        assert (active["ip"], active["role"], active["image"], active["bank_mode"]) == (ip, role, image, "one")
        assert active["baseline"] == BASELINE[role]
        self.writes.append((role, active["phase"]))
        self.events.append((role, active["phase"]))
        if self.issue == f"uncertain {active['phase']}":
            raise TimeoutError("submission timed out")
        return f"{len(self.writes):08x}"

    def status(self, job, role, ip):
        assert self.saved["lab_firmware"]["active"]["job"] == job
        phase = self.writes[-1][1]
        if self.issue == "unsettled":
            return "running"
        if phase == "update" and self.issue != "forged success":
            self.devices[role].update(firmware="2.6.0", active_bank=2)
        if phase == "restore" and self.issue != "unverified restore":
            self.devices[role].update(firmware="2.5.0", active_bank=1)
        return "failure" if phase == "update" and self.issue == "failed update" else "success"

    def post_operation(self, role, *, after):
        self.now += 0.1
        assert self.now > after
        device = {**self.devices[role], "observed": self.now}
        self.events.append((role, device["firmware"]))
        return device

    def run(self, **kwargs):
        self.runner.run(PLAN, ENDPOINTS, STAGED, **kwargs)


@pytest.fixture
def runner_module(monkeypatch):
    monkeypatch.syspath_prepend(str(Path(__file__).parents[1] / "dev-host/bench-controller"))
    return importlib.import_module("lab_firmware")


def test_serial_one_bank_updates_and_independent_restores(runner_module):
    lab = Lab(runner_module)
    lab.run(operator_approved_hardware=True)
    assert lab.events == [
        ("cpe", "2.5.0"), ("cpe", "update"), ("cpe", "2.6.0"), ("cpe", "restore"), ("cpe", "2.5.0"),
        ("ap", "2.5.0"), ("ap", "update"), ("ap", "2.6.0"), ("ap", "restore"), ("ap", "2.5.0"),
    ]
    assert lab.saved["lab_firmware"]["active"] is None


@pytest.mark.parametrize(("issue", "error", "restore", "blocked"), [
    ("failed update", "update failed", True, False),
    ("uncertain update", "submission timed out", False, True),
    ("uncertain restore", "submission timed out", True, True),
    ("unsettled", "job timed out", False, True),
    ("forged success", "transition is unverified", False, True),
    ("unverified restore", "verification timed out", True, True),
])
def test_stops_after_first_failure(runner_module, issue, error, restore, blocked):
    lab = Lab(runner_module)
    lab.issue = issue
    expected = TimeoutError if issue.startswith("uncertain") else runner_module.LabFirmwareError
    with pytest.raises(expected, match=error):
        lab.run(operator_approved_hardware=True)
    assert lab.writes == [("cpe", "update")] + ([("cpe", "restore")] if restore else [])
    assert (lab.saved["lab_firmware"]["active"] is not None) is blocked
    with pytest.raises(runner_module.LabFirmwareError, match="already started"):
        lab.run(operator_approved_hardware=True)


@pytest.mark.parametrize("approval", [{}, {"operator_approved_hardware": "true"}])
def test_requires_explicit_operator_approval(runner_module, approval):
    lab = Lab(runner_module)
    with pytest.raises(runner_module.LabFirmwareError, match="operator approval"):
        lab.run(**approval)
    assert lab.events == []
    assert "lab_firmware" not in lab.saved


def test_baseline_must_match_before_writes(runner_module):
    lab = Lab(runner_module)
    lab.devices["cpe"]["active_bank"] = 2
    with pytest.raises(runner_module.LabFirmwareError, match="verification timed out"):
        lab.run(operator_approved_hardware=True)
    assert lab.writes == []
