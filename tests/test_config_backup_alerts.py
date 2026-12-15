from datetime import datetime, timedelta
from unittest.mock import AsyncMock

import pytest

from updater import database as db
from updater.poller import NetworkPoller, _scrub_config_secrets


def test_tachyon_snapshot_scrub_preserves_secret_change_signal():
    first = _scrub_config_secrets(
        {"system": {"users": [{"password": "$1$salt$first"}]}}, "tachyon"
    )
    second = _scrub_config_secrets(
        {"system": {"users": [{"password": "$1$salt$second"}]}}, "tachyon"
    )
    value = first["system"]["users"][0]["password"]
    assert value.startswith("[redacted:")
    assert "$1$" not in str(first)
    assert value != second["system"]["users"][0]["password"]


@pytest.mark.asyncio
async def test_three_failed_config_polls_send_one_alert_and_audit(mock_db, monkeypatch):
    db.upsert_access_point("10.0.0.1", "root", "password")
    for _ in range(3):
        db.update_device_config_poll_status("10.0.0.1", "timeout", "timeout")

    poller = NetworkPoller()
    notify = AsyncMock()
    monkeypatch.setattr(poller, "_notify_device_offline", notify)
    await poller._check_config_backup_alert("10.0.0.1")
    await poller._check_config_backup_alert("10.0.0.1")

    assert notify.await_count == 1
    rows = db.get_audit_log(action="config_backup.alert")
    assert len(rows) == 1
    assert rows[0]["username"] == "scheduler"


@pytest.mark.asyncio
async def test_stale_config_backup_alerts_and_success_clears_latch(mock_db, monkeypatch):
    db.upsert_access_point("10.0.0.2", "root", "password")
    old = (datetime.now() - timedelta(hours=49)).isoformat()
    mock_db.execute(
        "UPDATE devices SET last_config_backup_at = ? WHERE ip = ?",
        (old, "10.0.0.2"),
    )
    poller = NetworkPoller()
    notify = AsyncMock()
    monkeypatch.setattr(poller, "_notify_device_offline", notify)
    await poller._check_config_backup_alert("10.0.0.2")
    assert notify.await_count == 1

    db.update_device_config_poll_status("10.0.0.2", "ok")
    status = db.get_config_backup_status("10.0.0.2")
    assert status["config_backup_alerted"] == 0
    assert datetime.fromisoformat(status["backup_at"]) > datetime.now() - timedelta(minutes=1)
