from datetime import datetime, timedelta, timezone
from unittest.mock import AsyncMock, Mock

import pytest

from updater import app
from updater import database as db
from updater.scheduler import AutoUpdateScheduler

WINDOW = ("firmware", "2026-06-02")
DEVICES = ("192.0.2.10", "192.0.2.11")
NOW = datetime(2026, 6, 2, 3, 15, tzinfo=timezone.utc)
LOCATION = "60601"


def runner_job(job_id="weather-job", *, scheduled=True):
    return app.UpdateJob(
        job_id=job_id,
        started_at=NOW.replace(tzinfo=None),
        is_scheduled=scheduled,
        schedule_timezone="UTC",
        window_key=WINDOW if scheduled else None,
        device_order=list(DEVICES),
        devices={ip: app.DeviceStatus(ip=ip, role="ap") for ip in DEVICES},
    )


@pytest.fixture
def weather_runner(mock_db, monkeypatch):
    db.set_settings({"weather_check_enabled": "true", "zip_code": LOCATION})
    scheduler = AutoUpdateScheduler(AsyncMock(), AsyncMock(), utc_clock=lambda: NOW)
    scheduler._weather_location = LOCATION
    scheduler._weather_info = {
        "time": (NOW - timedelta(minutes=2)).isoformat(),
        "fetched_at": (NOW - timedelta(minutes=1)).isoformat(),
        "expires_at": (NOW + timedelta(minutes=10)).isoformat(),
        "temperature_c": 10.0,
    }
    monkeypatch.setattr(app, "get_scheduler", lambda: scheduler)
    monkeypatch.setattr(scheduler, "on_job_completed", Mock())
    monkeypatch.setattr(app, "_scheduled_job_guard", AsyncMock(return_value=(True, "")))
    monkeypatch.setattr(app, "broadcast", AsyncMock())
    for notifier in (app.slack, app.snmp, app.webhooks, app.email_notifier):
        monkeypatch.setattr(notifier, "notify_job_completed", AsyncMock())

    async def finish_device(job, ip, pass_number):
        job.devices[ip].status = "success"

    update = AsyncMock(side_effect=finish_device)
    monkeypatch.setattr(app, "_update_single_device", update)
    return scheduler, update


@pytest.mark.asyncio
async def test_weather_expiry_allows_active_recovery_and_closes_window(weather_runner, monkeypatch):
    scheduler, update = weather_runner
    job = runner_job()

    async def recover_after_weather_expires(job, ip, pass_number):
        job.devices[ip].status = "rebooting"
        app._persist_recovery_locator(job, ip)
        monkeypatch.setattr(scheduler, "_utc_clock", lambda: NOW + timedelta(minutes=10))
        assert db.get_firmware_window_stop(WINDOW) is None
        assert not job.cancelled
        job.devices[ip].status = "success"

    update.side_effect = recover_after_weather_expires
    await app.run_update_job(job, concurrency=2)

    update.assert_awaited_once_with(job, DEVICES[0], pass_number=1)
    assert [device.status for device in job.devices.values()] == ["success", "cancelled"]
    stop = db.get_firmware_window_stop(WINDOW)
    assert stop["gate"] == "weather"
    assert stop["device_ip"] == DEVICES[1]
    assert "unverified" in stop["reason"]

    refreshed_at = NOW + timedelta(minutes=11)
    scheduler._weather_info.update(
        time=refreshed_at.isoformat(),
        fetched_at=refreshed_at.isoformat(),
        expires_at=(refreshed_at + timedelta(minutes=10)).isoformat(),
    )
    monkeypatch.setattr(scheduler, "_utc_clock", lambda: refreshed_at)
    assert scheduler._weather_admission_reason(db.get_all_settings(), refreshed_at) is None
    db.resolve_firmware_window_stop(stop["id"], "operator", "Weather verified")
    assert not db.get_unresolved_firmware_window_stops()

    retry = runner_job("same-window-retry")
    update.reset_mock()
    await app.run_update_job(retry, concurrency=2)

    update.assert_not_awaited()
    assert retry.cancelled
    assert db.get_firmware_window_stop(WINDOW)["id"] == stop["id"]


@pytest.mark.asyncio
@pytest.mark.parametrize("failure", ["missing", "raises"])
async def test_unavailable_weather_check_stops_before_first_device(weather_runner, monkeypatch, failure):
    scheduler, update = weather_runner
    if failure == "missing":
        monkeypatch.setattr(app, "get_scheduler", lambda: None)
    else:
        monkeypatch.setattr(
            scheduler, "_weather_admission_reason", Mock(side_effect=RuntimeError("check failed")),
        )
    job = runner_job()

    await app.run_update_job(job, concurrency=2)

    update.assert_not_awaited()
    assert all(device.status == "cancelled" for device in job.devices.values())
    stop = db.get_firmware_window_stop(WINDOW)
    assert stop["gate"] == "weather"
    assert stop["device_ip"] == DEVICES[0]
    assert "unverified" in stop["reason"]


@pytest.mark.asyncio
@pytest.mark.parametrize("scheduled", [True, False], ids=["guard-disabled", "manual"])
async def test_missing_weather_does_not_block_disabled_guard_or_manual_job(
    weather_runner, scheduled,
):
    scheduler, update = weather_runner
    scheduler._weather_info = None
    if scheduled:
        db.set_settings({"weather_check_enabled": "false"})
    job = runner_job(scheduled=scheduled)

    await app.run_update_job(job, concurrency=2)

    assert [call.args[1] for call in update.await_args_list] == list(DEVICES)
    assert all(device.status == "success" for device in job.devices.values())
    assert db.get_firmware_window_stop(WINDOW) is None
    assert not db.get_unresolved_firmware_window_stops()
