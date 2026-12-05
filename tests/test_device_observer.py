import importlib.util
import json
from copy import deepcopy
from email.message import Message
from pathlib import Path
from types import SimpleNamespace
from unittest.mock import Mock

import pytest

PATH = Path(__file__).parents[1] / "dev-host/bench-controller/device_observer.py"
SPEC = importlib.util.spec_from_file_location("device_observer", PATH)
module = importlib.util.module_from_spec(SPEC)
SPEC.loader.exec_module(module)

ENDPOINTS = (("192.0.2.10", 443), ("192.0.2.11", 443))
USER = "readonly-account"
PASSWORD = "fake-observer-password"
TOKEN = "fake-observer-token"


def manifest():
    return {
        role: dict(address=ip, port=port, model="TNA-303X", serial="serial-" + role,
                   certificate_sha256=digit * 64, username=USER, password=PASSWORD)
        for role, (ip, port), digit in zip(module.ROLES, ENDPOINTS, "ab")
    }


class FakeLab:
    def __init__(self):
        self.now = 10
        self.bank = 1
        self.version = "1.15.0 rev 55159"
        self.calls = []
        self.journal = []
        self.state = {"run_id": "request-run"}
        devices = module.approved_devices(manifest(), ENDPOINTS, ("candidate", "candidate-password"))
        self.observer = module.DeviceObserver(
            devices, self.state, lambda entry: self.journal.append(deepcopy(entry)),
            transport=self.request, clock=lambda: self.now,
        )
        self.serial_override = {}
        self.unreachable = False
        self.delay = 0
        self.cache_age = None

    def request(self, device, method, path, body, headers, deadline):
        self.calls.append((device.address, method, path))
        assert headers["Cache-Control"] == "no-cache, no-store"
        if self.unreachable:
            raise TimeoutError(PASSWORD)
        self.now += self.delay
        reply = Message()
        if self.cache_age is not None:
            reply.add_header("Age", str(self.cache_age))
        if path == module.LOGIN:
            assert json.loads(body) == {"username": USER, "password": PASSWORD}
            reply.add_header("Set-Cookie", f"token={TOKEN}; Path=/; HttpOnly")
            payload = {"auth": True}
        else:
            assert headers["Cookie"] == f"token={TOKEN}"
            if path == module.SYSTEM:
                payload = {"system": {"model": device.model,
                                      "serial": self.serial_override.get(device.address, device.serial),
                                      "version": {"firmux": self.version}}}
            else:
                assert path == module.BOOTBANK
                payload = {"active": {"bootbank": self.bank, "firmux": self.version}}
        return reply, json.dumps(payload).encode()


def test_records_baseline_and_fresh_post_operation_with_read_only_requests(capsys):
    lab = FakeLab()
    lab.observer.baseline()
    lab.version, lab.bank = "1.16.0.r56201", 2
    lab.now = 30
    lab.observer.post_operation("cpe", after=29)
    assert len(lab.journal) == 2
    result = lab.journal[-1]["device_observer"]
    assert set(result["baseline"]) == {"ap", "cpe"}
    assert result["baseline"]["ap"]["serial"] == "serial-ap"
    assert result["baseline"]["cpe"]["firmware"] == "1.15.0.55159"
    assert result["baseline"]["cpe"]["active_bank"] == 1
    assert result["post_operation"]["cpe"] == [{
        "serial": "serial-cpe", "model": "TNA-303X", "firmware": "1.16.0.56201",
        "active_bank": 2, "started": 30, "observed": 30, "after": 29,
    }]
    assert lab.calls == [
        (ip, method, path)
        for ip in (ENDPOINTS[0][0], ENDPOINTS[1][0], ENDPOINTS[1][0])
        for method, path in (("POST", module.LOGIN), ("GET", module.SYSTEM), ("GET", module.BOOTBANK))
    ]
    output = repr(lab.journal) + repr(lab.observer._devices) + str(capsys.readouterr())
    assert all(secret not in output for secret in (USER, PASSWORD, TOKEN))


@pytest.mark.parametrize(("serial", "message"), [
    (None, "missing device identity"),
    ("wrong-serial", "unexpected device identity"),
    ("serial-ap", "unexpected device identity"),
])
def test_invalid_identity_never_records_partial_baseline(serial, message):
    lab = FakeLab()
    lab.serial_override[ENDPOINTS[1][0]] = serial
    with pytest.raises(module.ObservationError, match=message):
        lab.observer.baseline()
    assert not lab.journal
    assert "device_observer" not in lab.state


@pytest.mark.parametrize(("role", "after", "delay", "message"), [
    ("switch", 11, 0, "unexpected device role"),
    ("ap", 9, 0, "boundary is stale"),
    ("ap", 20, 0, "observation is stale"),
    ("ap", 11, 6, "observation is stale"),
])
def test_failed_post_operation_keeps_baseline(role, after, delay, message):
    lab = FakeLab()
    lab.observer.baseline()
    lab.now, lab.delay = 20, delay
    with pytest.raises(module.ObservationError, match=message):
        lab.observer.post_operation(role, after=after)
    assert len(lab.journal) == 1
    assert lab.state["device_observer"]["post_operation"] == {}


def test_unreachable_error_hides_transport_details(capsys):
    lab = FakeLab()
    lab.unreachable = True
    with pytest.raises(module.ObservationError, match="device is unreachable") as err:
        lab.observer.baseline()
    assert err.value.__suppress_context__
    assert PASSWORD not in str(err.value) + str(capsys.readouterr())
    assert not lab.journal


@pytest.mark.parametrize("patch", [
    {"serial": "serial-cpe"},
    {"certificate_sha256": "b" * 64},
    {"username": "candidate"},
    {"password": "candidate-password"},
    {"address": "192.0.2.99"},
])
def test_rejects_unapproved_manifest(patch):
    data = manifest()
    data["ap"].update(patch)
    with pytest.raises(module.ObservationError, match="invalid device observer manifest"):
        module.approved_devices(data, ENDPOINTS, ("candidate", "candidate-password"))


def test_transport_pins_device_before_sending_credentials(monkeypatch):
    conn = Mock()
    conn.sock = SimpleNamespace(getpeercert=lambda **_: b"other device certificate")
    make_connection = Mock(return_value=conn)
    monkeypatch.setattr(module.http.client, "HTTPSConnection", make_connection)
    device = module.Device(**manifest()["ap"])
    deadline = module.time.monotonic() + 10
    with pytest.raises(module.ObservationError, match="unexpected device certificate"):
        module.request_device(device, "POST", module.LOGIN, PASSWORD, {}, deadline)
    conn.connect.assert_called_once()
    conn.request.assert_not_called()
    conn.close.assert_called_once()


def test_transport_rejects_write_endpoint_before_connecting(monkeypatch):
    conn = Mock()
    monkeypatch.setattr(module.http.client, "HTTPSConnection", conn)
    with pytest.raises(module.ObservationError, match="allowlist"):
        module.request_device(module.Device(**manifest()["ap"]), "PUT", module.BOOTBANK, None, {}, 0)
    conn.assert_not_called()


def test_cached_response_fails_even_with_fresh_local_clock():
    lab = FakeLab()
    lab.observer.baseline()
    lab.now, lab.cache_age = 30, 1
    with pytest.raises(module.ObservationError, match="observation is stale"):
        lab.observer.post_operation("ap", after=29)
    assert lab.state["device_observer"]["post_operation"] == {}


def test_records_multiple_operations_without_reusing_a_boundary():
    lab = FakeLab()
    lab.observer.baseline()
    lab.now, lab.bank = 30, 2
    lab.observer.post_operation("ap", after=29)
    lab.now, lab.bank = 40, 1
    with pytest.raises(module.ObservationError, match="boundary is stale"):
        lab.observer.post_operation("ap", after=29)
    lab.observer.post_operation("ap", after=39)
    observations = lab.state["device_observer"]["post_operation"]["ap"]
    assert [item["active_bank"] for item in observations] == [2, 1]


def test_failed_journal_write_does_not_advance_observation():
    lab = FakeLab()
    lab.observer.baseline()

    def unavailable(_):
        raise OSError("journal unavailable")

    lab.observer._save = unavailable
    lab.now = 30
    with pytest.raises(OSError, match="journal unavailable"):
        lab.observer.post_operation("ap", after=29)
    assert lab.state["device_observer"]["post_operation"] == {}
