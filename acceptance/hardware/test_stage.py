from contextlib import nullcontext
from dataclasses import replace
from email.message import Message
import json
from time import monotonic, sleep
from unittest.mock import Mock

import pytest

from . import stage
from .test_live import test_manager_dev_hardware as live_case

real_connect = stage.connect


@pytest.fixture
def lab(monkeypatch):
    monkeypatch.setattr(stage, "READ_POLL_SECONDS", 0.001)
    ip = "192.0.2.4"
    device = stage.Device(ip, "ap")
    original = stage.State("lab-serial", "initial", 1, ("1.0", "0.9"), frozenset())
    configured = replace(original, config_hash="changed")
    upgraded = replace(original, active_bank=2, banks=("1.0", "1.1"))
    state = original
    responses = {
        "/api/aps": {"aps": [{"ip": ip, "enabled": True}]},
        "/api/cpes": {"cpes": []},
        "/api/switches": {"switches": []},
        "/api/active-jobs": {"jobs": []},
        "/api/settings": {"settings": {
            "schedule_enabled": "false", "autoupdate_enabled": "false", "config_auto_enforce": "false",
        }},
        f"/api/configs/{ip}/poll": {"success": True, "config_hash": "initial"},
        f"/api/configs/{ip}?limit=1": {"history": [{"id": 1, "ip": ip, "config_hash": "initial"}]},
    }
    session = Mock()
    session.json.side_effect = lambda method, path: responses[path]
    connect = Mock(side_effect=lambda: nullcontext(session))
    monkeypatch.setattr(stage, "connect", connect)

    def apply(change, *, deadline):
        nonlocal state
        state = change.after
        return stage.WriteResult.APPLIED

    bench = Mock()
    bench.has_lock.return_value = bench.ready.return_value = bench.idle.return_value = True
    bench.approved.side_effect = lambda candidate: candidate == device
    bench.read.side_effect = lambda _, **kwargs: state
    bench.expected_config.return_value = configured
    bench.supports_firmware_plan.return_value = True
    bench.expected_firmware.return_value = upgraded, (original,)
    bench.prepare_restore.return_value = bench.record.return_value = True
    bench.dry_run.return_value = (device,)
    bench.write.side_effect = apply
    return bench, responses, connect, device, original


def test_round_trip_checks_and_restores_each_change(lab):
    bench, _, _, device, original = lab
    stage.run(bench)
    bench.has_lock.assert_called_with("/var/lock/sixtyops-dev-hardware.lock")
    assert [call.args[0].operation for call in bench.write.call_args_list] == [
        "config write", "config restore", "firmware write", "firmware restore",
    ]
    assert bench.read(device, deadline=monotonic() + 1) == original
    for operation in ("config write", "config restore", "firmware write", "firmware restore"):
        entries = [call.args[2] for call in bench.record.call_args_list if call.args[1] == operation]
        assert entries == [
            "dry run started", "dry run passed", "write intent", "confirmed success",
            "read-back started", "read-back passed",
        ] + (["starting state verified"] if operation.endswith("write") else [])


def test_capable_target_runs_live_firmware_assertions(lab):
    bench, _, connection, device, original = lab
    bench.connect = connection
    live_case(bench, stage.firmware_plan)
    assert [call.args[0].operation for call in bench.write.call_args_list] == [
        "firmware write", "firmware restore",
    ]
    assert bench.read(device, deadline=monotonic() + 1) == original

    upgraded, _ = bench.expected_firmware.return_value
    bench.expected_firmware.return_value = upgraded, (upgraded,)
    bench.write.reset_mock()
    with pytest.raises(pytest.fail.Exception, match="Firmware plan cannot preserve starting state"):
        live_case(bench, stage.firmware_plan)
    bench.write.assert_not_called()


def test_firmware_rollback_recovers_changed_config(lab):
    bench, _, _, device, original = lab
    upgraded, _ = bench.expected_firmware.return_value
    migrated = replace(upgraded, config_hash="migrated")
    bench.expected_firmware.return_value = migrated, (
        replace(migrated, active_bank=1),
        replace(original, config_hash="migrated"),
    )
    stage.run(bench)
    assert [call.args[0].operation for call in bench.dry_run.call_args_list].count("firmware restore") == 2
    assert bench.write.call_args.args[0].operation == "config restore after firmware"
    assert bench.read(device, deadline=monotonic() + 1) == original


@pytest.mark.parametrize("reason", ["absent", "duplicate", "disabled", "unapproved", "new peer"])
def test_refuses_devices_outside_scope(lab, reason):
    bench, responses, _, device, original = lab
    aps = responses["/api/aps"]["aps"]
    if reason == "absent":
        aps.clear()
    elif reason == "duplicate":
        aps.extend(aps[:])
    elif reason == "disabled":
        aps[0]["enabled"] = False
    elif reason == "unapproved":
        aps[0]["ip"] = "192.0.2.5"
    else:
        bench.read.side_effect = None
        bench.read.return_value = replace(original, peers=frozenset({"192.0.2.5"}))
    with pytest.raises(stage.Refused):
        stage.run(bench)
    bench.write.assert_not_called()
    if reason != "new peer":
        bench.read.assert_not_called()


@pytest.mark.parametrize("guard", ["has_lock", "ready", "idle", "prepare_restore"])
def test_refuses_missing_bench_preconditions(lab, guard):
    bench, _, connect, _, _ = lab
    getattr(bench, guard).return_value = False
    with pytest.raises(stage.Refused):
        stage.run(bench)
    bench.write.assert_not_called()
    if guard in {"ready", "has_lock"}:
        connect.assert_not_called()


def test_refuses_firmware_jobs_and_inventory_drift(lab):
    bench, responses, _, device, _ = lab
    responses["/api/active-jobs"] = {"jobs": [{"job_id": "active"}]}
    with pytest.raises(stage.Refused, match="Firmware jobs"):
        stage.run(bench)
    responses["/api/active-jobs"] = {"jobs": []}
    settings = responses["/api/settings"]["settings"]
    settings["schedule_enabled"] = "true"
    with pytest.raises(stage.Refused, match="Automatic changes"):
        stage.run(bench)
    settings["schedule_enabled"] = "false"

    def remove_device(_, **kwargs):
        responses["/api/aps"]["aps"].clear()
        return (device,)

    bench.dry_run.side_effect = remove_device
    with pytest.raises(stage.Refused, match="left Manager dev inventory"):
        stage.run(bench)
    bench.write.assert_not_called()


@pytest.mark.parametrize("extra_target", [False, True])
def test_refuses_dry_run_with_wrong_scope(lab, extra_target):
    bench, _, _, device, _ = lab
    bench.dry_run.return_value = (device, stage.Device("192.0.2.5", "cpe", device.ip)) if extra_target else ()
    with pytest.raises(stage.Refused, match="Dry run refused"):
        stage.run(bench)
    bench.write.assert_not_called()


def test_settled_write_restores_after_read_back_expires(lab, monkeypatch):
    bench, _, _, device, original = lab
    initial_read = bench.read.side_effect
    monkeypatch.setattr(stage, "READ_BACK_SECONDS", 0.03)
    failed_reads = 0

    def read(candidate, *, deadline):
        nonlocal failed_reads
        if (bench.write.call_count == 1 and
                bench.record.call_args.args[2] == "read-back started"):
            failed_reads += 1
            raise TimeoutError()
        return initial_read(candidate, deadline=deadline)

    bench.read.side_effect = read
    with pytest.raises(stage.Refused, match="read-back expired and starting state is restored"):
        stage.run(bench)
    assert failed_reads > 1
    assert [call.args[0].operation for call in bench.write.call_args_list] == [
        "config write", "config restore",
    ]
    bench.record.assert_any_call(device, "config write", "starting state verified")
    assert bench.read(device, deadline=monotonic() + 1) == original


@pytest.mark.parametrize("fault", ["transport", "deadline"])
def test_recovers_after_active_jobs_read_back_failure(lab, monkeypatch, fault):
    bench, _, connect, device, original = lab
    with connect() as session:
        request = session.json.side_effect
    monkeypatch.setattr(stage, "READ_BACK_SECONDS", 0.05)
    failed = False

    def get(method, path):
        nonlocal failed
        if (not failed and path == "/api/active-jobs" and bench.write.call_count == 1
                and bench.record.call_args.args[2] == "read-back started"):
            failed = True
            if fault == "transport":
                raise stage.manager_login.ClientError("API request failed")
            sleep(5)
            pytest.fail("Active-jobs check exceeded the read-back window")
        return request(method, path)

    session.json.side_effect = get
    if fault == "deadline":
        with pytest.raises(stage.Refused, match="read-back expired and starting state is restored"):
            stage.run(bench)
        bench.record.assert_any_call(device, "config write", "read-back expired")
    else:
        stage.run(bench)
        bench.record.assert_any_call(device, "config write", "read-back passed")
        bench.record.assert_any_call(device, "firmware write", "starting state verified")
    assert failed
    bench.record.assert_any_call(device, "config write", "starting state verified")
    assert bench.read(device, deadline=monotonic() + 1) == original


def test_continues_firmware_restore_after_step_read_back_expires(lab, monkeypatch):
    bench, _, _, device, original = lab
    upgraded, _ = bench.expected_firmware.return_value
    upgraded = replace(upgraded, config_hash="migrated")
    first_restore = replace(upgraded, active_bank=original.active_bank)
    second_restore = replace(first_restore, banks=original.banks)
    bench.expected_firmware.return_value = upgraded, (first_restore, second_restore)
    initial_read = bench.read.side_effect
    monkeypatch.setattr(stage, "READ_BACK_SECONDS", 0.05)
    stalled = False

    def read(candidate, *, deadline):
        nonlocal stalled
        if (not stalled and bench.write.call_count == 4
                and bench.record.call_args.args[2] == "read-back started"):
            stalled = True
            sleep(5)
            pytest.fail("Firmware restore read exceeded its read-back window")
        return initial_read(candidate, deadline=deadline)

    bench.read.side_effect = read
    stage.run(bench)
    assert stalled
    assert [call.args[0].after for call in bench.write.call_args_list[3:]] == [
        first_restore, second_restore, original,
    ]
    bench.record.assert_any_call(device, "firmware restore", "read-back expired")
    bench.record.assert_any_call(device, "firmware write", "starting state verified")
    assert bench.read(device, deadline=monotonic() + 1) == original


@pytest.mark.parametrize("fault", ["writer", "identity", "scope", "audit", "lease", "busy", "unplanned"])
def test_keeps_recovery_record_when_restore_is_unsafe(lab, monkeypatch, fault):
    bench, responses, _, device, original = lab
    apply = bench.write.side_effect
    monkeypatch.setattr(stage, "READ_BACK_SECONDS", 0.025)
    monkeypatch.setattr(stage, "RECOVERY_SECONDS", 0.1)

    def dispatch(change, *, deadline):
        apply(change, deadline=deadline)
        if fault == "writer":
            raise TimeoutError()
        if fault == "identity":
            bench.read.side_effect = lambda *_args, **_kwargs: replace(change.after, serial="other")
        if fault == "scope":
            responses["/api/aps"]["aps"].clear()
        if fault == "audit":
            bench.record.return_value = False
        if fault == "lease":
            bench.has_lock.return_value = False
        if fault == "busy":
            bench.idle.return_value = False
        if fault == "unplanned":
            bench.read.side_effect = lambda *_args, **_kwargs: replace(original, config_hash="other")
        return stage.WriteResult.APPLIED

    bench.write.side_effect = dispatch
    with pytest.raises((stage.Refused, stage.DeadlineExceeded)):
        stage.run(bench)
    bench.write.assert_called_once()
    assert [call.args[2] for call in bench.record.call_args_list].count("write intent") == 1
    assert all(call.args[2] != "starting state verified" for call in bench.record.call_args_list)
    bench.prepare_restore.assert_called_once()


def test_stalled_write_leaves_recovery_pending(lab, monkeypatch):
    bench, _, _, device, _ = lab
    monkeypatch.setattr(stage, "WRITE_SECONDS", 0.025)

    def stall(_, *, deadline):
        assert 0 < deadline - monotonic() <= stage.WRITE_SECONDS
        sleep(5)
        pytest.fail("Write exceeded its deadline")

    bench.write.side_effect = stall
    with pytest.raises(stage.Refused, match="Write deadline expired"):
        stage.run(bench)
    bench.write.assert_called_once()
    bench.record.assert_called_with(device, "config write", "write intent")


def test_recovery_deadline_bounds_restore_write(lab, monkeypatch):
    bench, _, _, device, _ = lab
    apply = bench.write.side_effect
    monkeypatch.setattr(stage, "RECOVERY_SECONDS", 0.1)

    def dispatch(change, *, deadline):
        if change.operation == "config restore":
            assert 0 < deadline - monotonic() <= stage.RECOVERY_SECONDS
            sleep(5)
            pytest.fail("Restore exceeded its deadline")
        return apply(change, deadline=deadline)

    bench.write.side_effect = dispatch
    with pytest.raises(stage.Refused, match="Write deadline expired"):
        stage.run(bench)
    assert bench.write.call_count == 2
    bench.record.assert_called_with(device, "config restore", "write intent")


@pytest.mark.parametrize("failure", [None, "stage", "identity", "redirect"])
def test_run_uses_one_checked_session_and_revokes_it(lab, monkeypatch, failure):
    bench, responses, _, _, _ = lab
    checked_context = object()
    load_ca = Mock(return_value=checked_context)
    monkeypatch.setattr(stage.manager_login, "_manager_ssl_context", load_ca)
    monkeypatch.setenv("SIXTYOPS_TEST_URL", stage.DEV_ORIGIN)
    monkeypatch.setenv("SIXTYOPS_TEST_CA_FILE", "/tmp/synthetic-ca.pem")
    monkeypatch.setenv("SIXTYOPS_TEST_USER", "synthetic-user")
    monkeypatch.setenv("SIXTYOPS_TEST_PASS", "synthetic-password")
    routes = []

    def request(base, method, path, *, context, **kwargs):
        assert context is checked_context and base == stage.DEV_ORIGIN
        routes.append((method, path))
        headers = Message()
        if path == "/login":
            headers["Location"] = "/wrong" if failure == "redirect" else "/"
            headers["Set-Cookie"] = "session_id=synthetic-session-cookie; Path=/"
            return headers
        assert kwargs["headers"]["Cookie"] == "session_id=synthetic-session-cookie"
        if path == "/logout":
            headers["Location"] = "/login"
            return headers
        if path == "/api/users/me":
            role = "operator" if failure == "identity" else "admin"
            return json.dumps({"username": "synthetic-user", "role": role}).encode()
        return json.dumps(responses[path]).encode()

    monkeypatch.setattr(stage.manager_login, "_request", request)
    monkeypatch.setattr(stage, "connect", real_connect)
    if failure == "stage":
        responses["/api/aps"]["aps"].clear()
    with pytest.raises(stage.Refused) if failure else nullcontext():
        stage.run(bench)
    assert routes.count(("POST", "/login")) == 1
    assert routes[-1] == ("POST", "/logout")
    load_ca.assert_called_once()


def test_wrong_origin_stops_before_login(monkeypatch):
    checked_session = Mock()
    monkeypatch.setattr(stage.manager_login, "checked_session", checked_session)
    monkeypatch.setenv("SIXTYOPS_TEST_URL", "https://not-dev.invalid")
    with pytest.raises(stage.Refused, match="origin"), stage.connect():
        pytest.fail("Connected to an unapproved origin")
    checked_session.assert_not_called()
