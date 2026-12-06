from datetime import datetime, timedelta, timezone
from unittest.mock import AsyncMock, Mock

import pytest

from updater import app
from updater import database as db
from updater.scheduler import AutoUpdateScheduler


@pytest.fixture(autouse=True)
def _reset_window_closure_latch():
    app._closed_scheduled_firmware_windows.clear()
    yield
    app._closed_scheduled_firmware_windows.clear()


WINDOW = ("firmware", "2026-06-02")
NEXT_WINDOW = ("firmware", "2026-06-03")
DEVICES = ("192.0.2.10", "192.0.2.11")
TARGETS = (
    ("tna-30x", "TNA-301", "tna-30x-1.2.3-r123.bin", "a" * 64),
    ("tna-303l", "TNA-303L", "tna-303l-1.2.3-r123.bin", "b" * 64),
)
NOW = datetime(2026, 6, 2, 3, 15, tzinfo=timezone.utc)
WINDOW_START = NOW.replace(minute=0)
EXPIRES = NOW + timedelta(minutes=10)
CUTOFF = NOW + timedelta(minutes=30)
LOCATION = "60601"
WEATHER_DEFERRAL = "Weather Guard is unverified. Remaining devices will retry next window."


def admit_targets(window=WINDOW, cutoff=CUTOFF):
    return [
        db.record_firmware_window_admission(family, sha, window, cutoff.isoformat())
        for family, _, _, sha in TARGETS
    ]


def runner_job(job_id="weather-job", *, window=WINDOW, scheduled=True):
    return app.UpdateJob(
        job_id=job_id,
        started_at=NOW.replace(tzinfo=None),
        is_scheduled=scheduled,
        schedule_timezone="UTC",
        schedule_days=["tue", "wed"],
        start_hour=3,
        end_hour=5,
        window_key=window if scheduled else None,
        device_order=list(DEVICES),
        device_roles=dict(zip(DEVICES, ("cpe", "ap"))),
        device_firmware_map={ip: target[2] for ip, target in zip(DEVICES, TARGETS)},
        devices={
            ip: app.DeviceStatus(ip=ip, role=role, model=target[1])
            for ip, role, target in zip(DEVICES, ("cpe", "ap"), TARGETS)
        },
    )


@pytest.fixture
def weather_runner(mock_db, monkeypatch):
    class Clock(datetime):
        current = NOW

        @classmethod
        def now(cls, tz=None):
            if tz is None:
                return cls.current.replace(tzinfo=None)
            return cls.current.astimezone(tz)

    monkeypatch.setattr(app, "datetime", Clock)
    for _, _, name, sha in TARGETS:
        db.register_firmware(name, sha256=sha)

    db.set_settings({"weather_check_enabled": "true", "zip_code": LOCATION})
    scheduler = AutoUpdateScheduler(AsyncMock(), AsyncMock(), utc_clock=lambda: Clock.current)
    scheduler._weather_location = LOCATION
    scheduler._weather_info = {
        "time": (NOW - timedelta(minutes=2)).isoformat(),
        "fetched_at": (NOW - timedelta(minutes=1)).isoformat(),
        "expires_at": EXPIRES.isoformat(),
        "temperature_c": 10.0,
    }
    monkeypatch.setattr(app, "get_scheduler", lambda: scheduler)
    monkeypatch.setattr(scheduler, "on_job_completed", Mock())
    monkeypatch.setattr(app, "_scheduled_job_guard", AsyncMock(return_value=(True, "")))
    monkeypatch.setattr(app.rollout_gate, "current_scheduled_admission_decision", lambda: (True, ""))
    monkeypatch.setattr(app, "broadcast", AsyncMock())
    for notifier in (app.slack, app.snmp, app.webhooks, app.email_notifier):
        monkeypatch.setattr(notifier, "notify_job_completed", AsyncMock())

    async def finish_device(job, ip, pass_number):
        job.devices[ip].status = "success"

    update = AsyncMock(side_effect=finish_device)
    monkeypatch.setattr(app, "_update_single_device", update)
    return scheduler, update, Clock


def assert_weather_deferral(job, ips):
    assert job._deferred_admission_ips == set(ips)
    for ip in ips:
        device = job.devices[ip]
        assert device.status == "pending"
        assert device.deferral_reason == "cutoff_reached"
        assert device.deferral_message == WEATHER_DEFERRAL
        assert device.error is None
    assert db.get_firmware_window_stop(WINDOW) is None
    assert not db.get_unresolved_firmware_window_stops()


@pytest.mark.asyncio
async def test_weather_expiry_defers_queue_and_persists_cutoffs(weather_runner, monkeypatch, tmp_path):
    scheduler, update, clock = weather_runner
    before = admit_targets()
    earlier = WINDOW_START - timedelta(minutes=5)
    spare = db.record_firmware_window_admission("tna-30x", "c" * 64, WINDOW, earlier.isoformat())
    other_window = db.record_firmware_window_admission(
        "tna-30x", "d" * 64, NEXT_WINDOW, CUTOFF.isoformat(),
    )
    job = runner_job()

    async def recover_after_weather_expires(job, ip, pass_number):
        job.devices[ip].status = "rebooting"
        app._persist_recovery_locator(job, ip)
        clock.current = EXPIRES
        assert not job.cancelled
        job.devices[ip].status = "success"

    finish_device = update.side_effect
    update.side_effect = recover_after_weather_expires
    await app.run_update_job(job, concurrency=2)

    update.assert_awaited_once_with(job, DEVICES[0], pass_number=1)
    assert job.devices[DEVICES[0]].status == "success"
    assert_weather_deferral(job, DEVICES[1:])
    assert db.get_latest_resolved_firmware_window_stop(DEVICES[1], NEXT_WINDOW) is None
    completion = scheduler.on_job_completed.call_args
    assert completion.args == (job.job_id, 1, 0)
    assert completion.kwargs["deferral_reasons"] == {DEVICES[1]: "cutoff_reached"}
    shortened = admit_targets()
    assert shortened == [dict(row, cutoff_utc=WINDOW_START.isoformat()) for row in before]
    assert db.record_firmware_window_admission("tna-30x", "c" * 64, WINDOW, CUTOFF.isoformat()) == spare
    assert db.record_firmware_window_admission(
        "tna-30x", "d" * 64, NEXT_WINDOW, CUTOFF.isoformat(),
    ) == other_window

    firmware = TARGETS[0][2]
    (tmp_path / firmware).write_bytes(b"firmware")
    monkeypatch.setattr(app, "FIRMWARE_DIR", tmp_path)
    monkeypatch.setattr(app, "_manual_update_window_key", AsyncMock(return_value=WINDOW))
    monkeypatch.setattr(db, "get_access_point", lambda ip: {
        "role": "ap", "model": "TNA-301", "username": "user", "password": "test",
    })
    spawn = Mock()
    monkeypatch.setattr(app, "_spawn_update_job", spawn)
    manual = await app.update_single_device_endpoint(
        ip=DEVICES[1], firmware_file=firmware, firmware_file_303l="", firmware_file_tns100="",
        bank_mode="one", session={"role": "operator"},
    )
    manual_job = app.update_jobs.pop(manual["job_id"])
    update.side_effect = finish_device
    await app.run_update_job(manual_job, concurrency=1)
    assert manual_job.devices[DEVICES[1]].status == "success"

    restarted = AutoUpdateScheduler(AsyncMock(), AsyncMock(), utc_clock=lambda: clock.current)
    restarted._weather_location = LOCATION
    restarted.on_job_completed = Mock()

    def refresh_weather():
        restarted._weather_info = {
            "time": clock.current.isoformat(),
            "fetched_at": clock.current.isoformat(),
            "expires_at": (clock.current + timedelta(minutes=10)).isoformat(),
            "temperature_c": 10.0,
        }

    monkeypatch.setattr(app, "get_scheduler", lambda: restarted)
    clock.current = NOW - timedelta(minutes=5)
    refresh_weather()
    assert restarted._weather_admission_reason(db.get_all_settings(), clock.current) is None
    retry = runner_job("same-window-retry")
    update.reset_mock()
    await app.run_update_job(retry, concurrency=1)

    update.assert_not_awaited()
    assert all(device.deferral_reason == "cutoff_reached" for device in retry.devices.values())
    assert all(device.deferral_message != WEATHER_DEFERRAL for device in retry.devices.values())

    clock.current = NOW + timedelta(days=1)
    refresh_weather()
    assert [row["ordinal"] for row in admit_targets(NEXT_WINDOW, CUTOFF + timedelta(days=1))] == [2, 2]
    await app.run_update_job(runner_job("next-window", window=NEXT_WINDOW), concurrency=1)
    assert [call.args[1] for call in update.await_args_list] == list(DEVICES)


@pytest.mark.asyncio
@pytest.mark.parametrize("window_ending", [False, True], ids=["cutoff", "window-end"])
async def test_closed_admission_takes_precedence_over_expired_weather(
    weather_runner, monkeypatch, window_ending,
):
    scheduler, update, clock = weather_runner
    clock.current = NOW.replace(hour=5) if window_ending else EXPIRES
    cutoff = clock.current + timedelta(minutes=1) if window_ending else EXPIRES
    before = admit_targets(cutoff=cutoff)
    weather_check = Mock(wraps=scheduler._weather_admission_reason)
    monkeypatch.setattr(scheduler, "_weather_admission_reason", weather_check)
    job = runner_job()

    await app.run_update_job(job, concurrency=1)

    update.assert_not_awaited()
    weather_check.assert_not_called()
    assert all(
        device.deferral_reason == ("window_closed" if window_ending else "cutoff_reached")
        for device in job.devices.values()
    )
    assert all(device.deferral_message != WEATHER_DEFERRAL for device in job.devices.values())
    assert db.get_firmware_window_stop(WINDOW) is None
    assert admit_targets() == before


@pytest.mark.asyncio
@pytest.mark.parametrize("operation", ["write", "read-back"])
async def test_cutoff_persistence_failure_stops_window(weather_runner, operation):
    scheduler, update, clock = weather_runner
    before = admit_targets()
    trigger_action = (
        "RAISE(ABORT, 'second cutoff write failed')" if operation == "write" else "RAISE(IGNORE)"
    )
    with db.get_db() as conn:
        conn.execute(
            "CREATE TRIGGER reject_cutoff BEFORE UPDATE OF cutoff_utc ON firmware_window_timing "
            "WHEN EXISTS (SELECT 1 FROM firmware_window_timing "
            "WHERE cutoff_utc = NEW.cutoff_utc) "
            f"BEGIN SELECT {trigger_action}; END"
        )
    job = runner_job()

    async def finish_device_after_expiry(job, ip, pass_number):
        clock.current = EXPIRES
        job.devices[ip].status = "success"

    update.side_effect = finish_device_after_expiry
    await app.run_update_job(job, concurrency=1)

    update.assert_awaited_once_with(job, DEVICES[0], pass_number=1)
    assert [device.status for device in job.devices.values()] == ["success", "cancelled"]
    assert admit_targets() == before
    stop = db.get_firmware_window_stop(WINDOW)
    assert stop["gate"] == "admission"
    assert "Could not persist firmware window cutoffs" in stop["reason"]
    assert db.get_unresolved_firmware_window_stops()[0]["id"] == stop["id"]

    scheduler._weather_info.update(
        time=clock.current.isoformat(),
        fetched_at=clock.current.isoformat(),
        expires_at=(clock.current + timedelta(minutes=10)).isoformat(),
    )
    assert scheduler._weather_admission_reason(db.get_all_settings(), clock.current) is None
    retry = runner_job("same-window-retry")
    update.reset_mock()
    await app.run_update_job(retry, concurrency=1)

    update.assert_not_awaited()
    assert retry.cancelled
    assert db.get_firmware_window_stop(WINDOW)["id"] == stop["id"]


@pytest.mark.asyncio
@pytest.mark.parametrize("stop_result", ["raises", None])
async def test_missing_stop_record_blocks_same_window_admission(
    weather_runner, monkeypatch, caplog, stop_result,
):
    scheduler, update, clock = weather_runner
    before = admit_targets()
    monkeypatch.setattr(app, "_closed_scheduled_firmware_windows", set())
    with db.get_db() as conn:
        conn.execute(
            "CREATE TRIGGER reject_cutoff BEFORE UPDATE OF cutoff_utc ON firmware_window_timing "
            "BEGIN SELECT RAISE(ABORT, 'cutoff storage unavailable'); END"
        )
    stop_write = (
        Mock(side_effect=RuntimeError("stop storage unavailable"))
        if stop_result == "raises"
        else Mock(return_value=None)
    )
    job = runner_job()

    async def finish_device_after_expiry(job, ip, pass_number):
        clock.current = EXPIRES
        job.devices[ip].status = "success"

    update.side_effect = finish_device_after_expiry
    with monkeypatch.context() as patch:
        patch.setattr(db, "stop_firmware_window", stop_write)
        await app.run_update_job(job, concurrency=1)

    stop_write.assert_called_once()
    update.assert_awaited_once_with(job, DEVICES[0], pass_number=1)
    assert [device.status for device in job.devices.values()] == ["success", "cancelled"]
    assert any(
        record.levelname == "ERROR"
        and "admission and stop persistence failed" in record.getMessage()
        for record in caplog.records
    )

    with db.get_db() as conn:
        conn.execute("DROP TRIGGER reject_cutoff")
    assert admit_targets() == before
    assert db.get_firmware_window_stop(WINDOW) is None
    scheduler._weather_info.update(
        time=clock.current.isoformat(),
        fetched_at=clock.current.isoformat(),
        expires_at=(clock.current + timedelta(minutes=10)).isoformat(),
    )
    assert scheduler._weather_admission_reason(db.get_all_settings(), clock.current) is None
    update.reset_mock()

    with pytest.raises(RuntimeError, match="admission is closed for this window"):
        await app._start_scheduled_update(
            ap_ips=[], firmware_file=TARGETS[0][2], window_key=WINDOW,
        )

    update.assert_not_awaited()


@pytest.mark.asyncio
async def test_low_temperature_defers_with_scheduler_reason(weather_runner):
    scheduler, update, clock = weather_runner
    admit_targets()
    scheduler._weather_info["temperature_c"] = -20.0
    reason = scheduler._weather_admission_reason(db.get_all_settings(), clock.current)
    assert reason.startswith("Temperature ")
    job = runner_job()

    await app.run_update_job(job, concurrency=1)

    update.assert_not_awaited()
    for device in job.devices.values():
        assert device.deferral_reason == "cutoff_reached"
        assert device.deferral_message == f"{reason}. Remaining devices will retry next window."
    assert db.get_firmware_window_stop(WINDOW) is None


@pytest.mark.asyncio
@pytest.mark.parametrize("failure", ["missing", "raises"])
async def test_unavailable_weather_check_defers_queue(weather_runner, monkeypatch, failure):
    scheduler, update, _ = weather_runner
    admit_targets()
    if failure == "missing":
        monkeypatch.setattr(app, "get_scheduler", lambda: None)
    else:
        monkeypatch.setattr(
            scheduler, "_weather_admission_reason", Mock(side_effect=RuntimeError("check failed")),
        )
    job = runner_job()

    await app.run_update_job(job, concurrency=1)

    update.assert_not_awaited()
    assert_weather_deferral(job, DEVICES)
    assert all(row["cutoff_utc"] == WINDOW_START.isoformat() for row in admit_targets())


@pytest.mark.asyncio
@pytest.mark.parametrize("scheduled", [True, False], ids=["guard-disabled", "manual"])
async def test_missing_weather_does_not_block_disabled_guard_or_manual_job(
    weather_runner, scheduled,
):
    scheduler, update, _ = weather_runner
    scheduler._weather_info = None
    if scheduled:
        admit_targets()
        db.set_settings({"weather_check_enabled": "false"})
    job = runner_job(scheduled=scheduled)

    await app.run_update_job(job, concurrency=1)

    assert [call.args[1] for call in update.await_args_list] == list(DEVICES)
    assert all(device.status == "success" for device in job.devices.values())
    assert db.get_firmware_window_stop(WINDOW) is None
