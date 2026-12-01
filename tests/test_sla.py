"""Tests for SLA / Uptime Tracking."""

from datetime import datetime, timedelta
from unittest.mock import patch

import pytest


class TestUptimeDatabase:
    """Test uptime tracking database functions."""

    def test_record_uptime_event(self, mock_db):
        from updater.database import record_uptime_event
        record_uptime_event("10.0.0.1", "ap", "down", details="Connection refused")
        events = mock_db.execute(
            "SELECT * FROM device_uptime_events WHERE ip = ? ORDER BY id DESC",
            ("10.0.0.1",),
        ).fetchall()
        assert len(events) == 1
        assert events[0]["ip"] == "10.0.0.1"
        assert events[0]["device_type"] == "ap"
        assert events[0]["event"] == "down"
        assert events[0]["details"] == "Connection refused"

    def test_record_up_event(self, mock_db):
        from updater.database import record_uptime_event
        record_uptime_event("10.0.0.1", "ap", "down")
        record_uptime_event("10.0.0.1", "ap", "up")
        events = mock_db.execute(
            "SELECT * FROM device_uptime_events WHERE ip = ? ORDER BY id DESC",
            ("10.0.0.1",),
        ).fetchall()
        assert len(events) == 2
        assert events[0]["event"] == "up"  # Most recent first
        assert events[1]["event"] == "down"

    def test_cleanup_old_events(self, mock_db):
        from updater.database import cleanup_old_uptime_events
        old_date = (datetime.now() - timedelta(days=200)).isoformat()
        recent_date = datetime.now().isoformat()
        mock_db.execute(
            "INSERT INTO device_uptime_events (ip, device_type, event, occurred_at) VALUES (?, ?, ?, ?)",
            ("10.0.0.1", "ap", "down", old_date),
        )
        mock_db.execute(
            "INSERT INTO device_uptime_events (ip, device_type, event, occurred_at) VALUES (?, ?, ?, ?)",
            ("10.0.0.1", "ap", "up", recent_date),
        )
        mock_db.commit()
        cleanup_old_uptime_events(max_age_days=180)
        rows = mock_db.execute("SELECT COUNT(*) FROM device_uptime_events").fetchone()[0]
        assert rows == 1


class TestPollerUptimeTransition:
    """Test uptime transition detection in poller."""

    def test_transition_down(self):
        from updater.poller import NetworkPoller
        poller = NetworkPoller.__new__(NetworkPoller)
        with patch("updater.database.record_uptime_event") as mock_record:
            poller._check_uptime_transition("10.0.0.1", "ap", None, "Connection refused")
            mock_record.assert_called_once_with("10.0.0.1", "ap", "down", details="Connection refused")

    def test_transition_up(self):
        from updater.poller import NetworkPoller
        poller = NetworkPoller.__new__(NetworkPoller)
        with patch("updater.database.record_uptime_event") as mock_record:
            poller._check_uptime_transition("10.0.0.1", "ap", "was down", None)
            mock_record.assert_called_once_with("10.0.0.1", "ap", "up")

    def test_no_transition_still_up(self):
        from updater.poller import NetworkPoller
        poller = NetworkPoller.__new__(NetworkPoller)
        with patch("updater.database.record_uptime_event") as mock_record:
            poller._check_uptime_transition("10.0.0.1", "ap", None, None)
            mock_record.assert_not_called()

    def test_no_transition_still_down(self):
        from updater.poller import NetworkPoller
        poller = NetworkPoller.__new__(NetworkPoller)
        with patch("updater.database.record_uptime_event") as mock_record:
            poller._check_uptime_transition("10.0.0.1", "ap", "err1", "err2")
            mock_record.assert_not_called()


class TestUptimeAPI:
    @pytest.mark.parametrize("client_fixture", ["client", "authed_client", "viewer_client"])
    def test_fleet_uptime_route_returns_404(self, request, client_fixture):
        client = request.getfixturevalue(client_fixture)
        assert client.get("/api/uptime/fleet", follow_redirects=False).status_code == 404
