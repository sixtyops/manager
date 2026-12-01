"""Automatic config polling uses Manager's configured timezone."""

from datetime import datetime, timezone
from unittest.mock import AsyncMock

import pytest

from updater import database as db
from updater import poller as poller_module
from updater.poller import NetworkPoller


class FixedDateTime(datetime):
    local_now = datetime(2026, 1, 2, 9, 0)
    utc_now = datetime(2026, 1, 2, 12, 0)

    @classmethod
    def now(cls, tz=None):
        if tz is None:
            return cls.local_now
        return cls.fromtimestamp(cls.utc_now.replace(tzinfo=timezone.utc).timestamp(), tz)


@pytest.mark.asyncio
async def test_auto_timezone_uses_manager_zone_for_daily_hour(monkeypatch, mock_db):
    db.set_setting("timezone", "auto")
    db.set_setting("config_enforce_hour", "4")
    monkeypatch.setattr(poller_module, "datetime", FixedDateTime)
    monkeypatch.setattr(poller_module.services, "get_timezone", AsyncMock(return_value="America/Los_Angeles"))
    poller = NetworkPoller()
    poller._last_config_poll_hydrated = True
    poller._last_config_poll = datetime(2026, 1, 1, 12, 0)
    poller.poll_all_configs = AsyncMock()

    await poller._maybe_poll_configs()

    poller_module.services.get_timezone.assert_awaited_once()
    poller.poll_all_configs.assert_awaited_once()


@pytest.mark.asyncio
async def test_explicit_timezone_does_not_resolve_auto_zone(monkeypatch, mock_db):
    db.set_setting("timezone", "America/Los_Angeles")
    db.set_setting("config_enforce_hour", "4")
    monkeypatch.setattr(poller_module, "datetime", FixedDateTime)
    resolve = AsyncMock()
    monkeypatch.setattr(poller_module.services, "get_timezone", resolve)
    poller = NetworkPoller()
    poller._last_config_poll_hydrated = True
    poller._last_config_poll = datetime(2026, 1, 1, 12, 0)
    poller.poll_all_configs = AsyncMock()

    await poller._maybe_poll_configs()

    resolve.assert_not_awaited()
    poller.poll_all_configs.assert_awaited_once()


@pytest.mark.asyncio
async def test_timezone_resolution_failure_skips_poll_and_keeps_timestamp(monkeypatch, mock_db):
    db.set_setting("timezone", "auto")
    db.set_setting("last_config_poll_at", "unchanged")
    monkeypatch.setattr(poller_module.services, "get_timezone", AsyncMock(side_effect=RuntimeError("lookup failed")))
    poller = NetworkPoller()
    poller.poll_all_configs = AsyncMock()

    await poller._maybe_poll_configs()

    poller.poll_all_configs.assert_not_awaited()
    assert db.get_setting("last_config_poll_at") == "unchanged"


@pytest.mark.parametrize("resolved_zone", ["Not/A_Real_Zone", ""])
@pytest.mark.parametrize("catch_up", [False, True], ids=["daily", "catch-up"])
@pytest.mark.asyncio
async def test_invalid_resolved_timezone_skips_due_poll_and_keeps_timestamp(
    monkeypatch, mock_db, resolved_zone, catch_up
):
    db.set_setting("timezone", "auto")
    db.set_setting("config_enforce_hour", "9")
    last_poll = "2026-01-01T07:00:00" if catch_up else "2026-01-01T09:00:00"
    db.set_setting("last_config_poll_at", last_poll)
    monkeypatch.setattr(poller_module, "datetime", FixedDateTime)
    monkeypatch.setattr(
        poller_module.services,
        "get_timezone",
        AsyncMock(return_value=resolved_zone),
    )
    poller = NetworkPoller()
    poller.poll_all_configs = AsyncMock()

    await poller._maybe_poll_configs()

    poller.poll_all_configs.assert_not_awaited()
    assert db.get_setting("last_config_poll_at") == last_poll


@pytest.mark.asyncio
async def test_timezone_resolution_recovers_on_next_due_poll(monkeypatch, mock_db):
    db.set_setting("timezone", "auto")
    db.set_setting("config_enforce_hour", "12")
    last_poll = "2026-01-01T09:00:00"
    db.set_setting("last_config_poll_at", last_poll)
    monkeypatch.setattr(poller_module, "datetime", FixedDateTime)
    resolve = AsyncMock(side_effect=["Not/A_Real_Zone", "UTC"])
    monkeypatch.setattr(poller_module.services, "get_timezone", resolve)
    poller = NetworkPoller()

    async def record_poll():
        poller._record_last_config_poll()

    poller.poll_all_configs = AsyncMock(side_effect=record_poll)

    await poller._maybe_poll_configs()
    assert db.get_setting("last_config_poll_at") == last_poll
    poller.poll_all_configs.assert_not_awaited()

    await poller._maybe_poll_configs()

    assert resolve.await_count == 2
    poller.poll_all_configs.assert_awaited_once()
    assert db.get_setting("last_config_poll_at") != last_poll


@pytest.mark.asyncio
async def test_stale_catch_up_runs_outside_daily_hour(monkeypatch, mock_db):
    db.set_setting("timezone", "UTC")
    monkeypatch.setattr(poller_module, "datetime", FixedDateTime)
    poller = NetworkPoller()
    poller._last_config_poll_hydrated = True
    poller._last_config_poll = datetime(2026, 1, 1, 2, 0)
    poller.poll_all_configs = AsyncMock()

    await poller._maybe_poll_configs()

    poller.poll_all_configs.assert_awaited_once()


@pytest.mark.asyncio
async def test_disabled_config_poll_does_not_resolve_timezone(monkeypatch, mock_db):
    db.set_setting("config_poll_enabled", "false")
    resolve = AsyncMock()
    monkeypatch.setattr(poller_module.services, "get_timezone", resolve)
    poller = NetworkPoller()
    poller.poll_all_configs = AsyncMock()

    await poller._maybe_poll_configs()

    resolve.assert_not_awaited()
    poller.poll_all_configs.assert_not_awaited()
