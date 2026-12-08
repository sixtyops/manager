from dataclasses import replace
from unittest.mock import Mock

import pytest

from . import stage


@pytest.fixture
def lab(monkeypatch):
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
    connect = Mock(return_value=session)
    monkeypatch.setattr(stage, "connect", connect)

    def apply(change):
        nonlocal state
        state = change.after
        return stage.WriteResult.APPLIED

    bench = Mock()
    bench.has_lock.return_value = bench.ready.return_value = bench.idle.return_value = True
    bench.approved.side_effect = lambda candidate: candidate == device
    bench.read.side_effect = lambda _: state
    bench.expected_states.return_value = configured, upgraded, (original,)
    bench.prepare_restore.return_value = True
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
    assert bench.read(device) == original
    for operation in ("config write", "config restore", "firmware write", "firmware restore"):
        entries = [call.args[2] for call in bench.record.call_args_list if call.args[1] == operation]
        assert entries == [
            "dry run started", "dry run passed", "write intent", "confirmed success",
            "read-back started", "read-back passed",
        ]


def test_firmware_rollback_recovers_changed_config(lab):
    bench, _, _, device, original = lab
    configured, upgraded, _ = bench.expected_states.return_value
    migrated = replace(upgraded, config_hash="migrated")
    bench.expected_states.return_value = (
        configured, migrated, (
            replace(migrated, active_bank=1),
            replace(original, config_hash="migrated"),
        ),
    )
    stage.run(bench)
    assert [call.args[0].operation for call in bench.dry_run.call_args_list].count("firmware restore") == 2
    assert bench.write.call_args.args[0].operation == "config restore after firmware"
    assert bench.read(device) == original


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

    def remove_device(_):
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


def test_lost_write_reply_reads_back_without_another_write(lab):
    bench, _, _, device, _ = lab
    apply = bench.write.side_effect

    def lose_reply(change):
        apply(change)
        raise TimeoutError("synthetic response lost")

    bench.write.side_effect = lose_reply
    with pytest.raises(stage.Refused, match="Write completion is unknown"):
        stage.run(bench)
    assert bench.write.call_count == 1
    bench.record.assert_any_call(device, "config write", "read-back passed")


def test_wrong_origin_and_rejected_login_stop_before_session(monkeypatch):
    login = Mock(return_value=1)
    session = Mock()
    monkeypatch.setattr(stage.manager_login, "main", login)
    monkeypatch.setattr(stage, "Session", session)
    monkeypatch.setenv("SIXTYOPS_TEST_URL", "https://not-dev.invalid")
    with pytest.raises(stage.Refused, match="origin"):
        stage.connect()
    login.assert_not_called()
    monkeypatch.setenv("SIXTYOPS_TEST_URL", stage.DEV_ORIGIN)
    with pytest.raises(stage.Refused, match="login refused"):
        stage.connect()
    login.assert_called_once_with("firmware-stop")
    session.assert_not_called()
