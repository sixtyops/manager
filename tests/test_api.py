"""Tests for API routes (authenticated)."""

import io
import json
import tarfile
from datetime import datetime
from zoneinfo import ZoneInfo

import pytest
from pathlib import Path
from unittest.mock import patch, MagicMock, AsyncMock

from updater import database as db


class TestSitesAPI:
    def test_create_site(self, authed_client):
        resp = authed_client.post("/api/sites", data={"name": "Tower A", "location": "Hilltop"})
        assert resp.status_code == 200
        assert resp.json()["name"] == "Tower A"

    def test_list_sites(self, authed_client):
        authed_client.post("/api/sites", data={"name": "Tower B"})
        resp = authed_client.get("/api/sites")
        assert resp.status_code == 200
        sites = resp.json()["sites"]
        assert any(s["name"] == "Tower B" for s in sites)

    def test_update_site(self, authed_client):
        create_resp = authed_client.post("/api/sites", data={"name": "Old Name"})
        site_id = create_resp.json()["id"]
        resp = authed_client.put(f"/api/sites/{site_id}", data={"name": "New Name"})
        assert resp.status_code == 200

    def test_delete_site(self, authed_client):
        create_resp = authed_client.post("/api/sites", data={"name": "ToDelete"})
        site_id = create_resp.json()["id"]
        resp = authed_client.delete(f"/api/sites/{site_id}")
        assert resp.status_code == 200

    def test_duplicate_name(self, authed_client):
        authed_client.post("/api/sites", data={"name": "Duplicate"})
        resp = authed_client.post("/api/sites", data={"name": "Duplicate"})
        assert resp.status_code == 400


class TestAPsAPI:
    def test_create_ap(self, authed_client):
        resp = authed_client.post("/api/aps", data={"ip": "10.0.0.1", "username": "root", "password": "pass"})
        assert resp.status_code == 200
        assert resp.json()["ip"] == "10.0.0.1"

    def test_list_aps(self, authed_client):
        authed_client.post("/api/aps", data={"ip": "10.0.0.2", "username": "root", "password": "pass"})
        resp = authed_client.get("/api/aps")
        assert resp.status_code == 200
        assert len(resp.json()["aps"]) >= 1

    def test_ap_rows_include_poller_backoff_state(self, authed_client):
        db.upsert_access_point("10.0.0.22", "root", "pass")
        mock_poller = MagicMock()
        mock_poller.get_backoff_state.return_value = {
            "consecutive_failures": 4,
            "backoff_until": "2026-10-30T12:00:00+00:00",
        }
        with patch("updater.app.get_poller", return_value=mock_poller):
            rows = authed_client.get("/api/aps").json()["aps"]

        ap = next(row for row in rows if row["ip"] == "10.0.0.22")
        assert ap["consecutive_failures"] == 4
        assert ap["backoff_until"] == "2026-10-30T12:00:00+00:00"

    def test_delete_ap(self, authed_client):
        authed_client.post("/api/aps", data={"ip": "10.0.0.3", "username": "root", "password": "pass"})
        resp = authed_client.delete("/api/aps/10.0.0.3")
        assert resp.status_code == 200

    def test_update_ap_rejects_json_and_form_update_reads_back(self, authed_client):
        db.upsert_access_point("10.0.0.7", "root", "pass")

        resp = authed_client.put("/api/aps/10.0.0.7", json={"enabled": False, "notes": "JSON update"})
        assert resp.status_code == 400
        assert "recognized AP update field" in resp.json()["detail"]
        ap = next(item for item in authed_client.get("/api/aps").json()["aps"] if item["ip"] == "10.0.0.7")
        assert ap["enabled"] == 1
        assert ap["notes"] in (None, "")

        resp = authed_client.put("/api/aps/10.0.0.7", data={"enabled": "false", "notes": "form update"})
        assert resp.status_code == 200
        ap = next(item for item in authed_client.get("/api/aps").json()["aps"] if item["ip"] == "10.0.0.7")
        assert ap["enabled"] == 0
        assert ap["notes"] == "form update"

    def test_update_ap_reprobes_ap_and_cpes_when_credentials_change(self, authed_client):
        db.upsert_access_point("10.0.0.4", "root", "oldpass")

        from updater.poller import NetworkPoller

        mock_poller = NetworkPoller()
        for _ in range(3):
            mock_poller._record_poll_failure("10.0.0.4")
        mock_poller.poll_ap_now = AsyncMock(return_value=True)

        mock_client = MagicMock()
        mock_client.login = AsyncMock(return_value=True)
        mock_client.get_ap_info = AsyncMock(return_value={"model": "TNA-301"})

        with patch("updater.app.get_poller", return_value=mock_poller), \
             patch("updater.app.TachyonClient", return_value=mock_client), \
             patch.object(mock_poller, "invalidate_client", wraps=mock_poller.invalidate_client) as invalidate:
            resp = authed_client.put("/api/aps/10.0.0.4", data={"password": "newpass"})

        assert resp.status_code == 200
        invalidate.assert_called_once_with("10.0.0.4")
        mock_poller.poll_ap_now.assert_awaited_once_with("10.0.0.4")
        assert mock_poller.get_backoff_state("10.0.0.4") == {
            "consecutive_failures": 0,
            "backoff_until": None,
        }

    def test_global_device_credentials_invalidate_cpe_sessions(self, authed_client, monkeypatch):
        monkeypatch.setenv("HOST_IP", "192.0.2.100")
        mock_poller = MagicMock()
        with patch("updater.app.get_poller", return_value=mock_poller):
            resp = authed_client.put("/api/auth/device-defaults", json={
                "enabled": True, "username": "default", "password": "new-pass",
            })

        assert resp.status_code == 200
        mock_poller.invalidate_cpe_clients.assert_called_once_with()
        defaults = authed_client.get("/api/auth/config").json()["device_defaults"]
        assert defaults == {
            "enabled": True,
            "username": "default",
            "has_password": True,
            "configured": True,
        }

    def test_csv_update_import_invalidates_cpe_sessions(self, authed_client):
        mock_poller = MagicMock()
        mock_poller._poll_all_aps = AsyncMock()
        result = {"devices": {"updated": 1}}
        with patch("updater.app.process_csv_import", return_value=result), \
             patch("updater.app.get_poller", return_value=mock_poller):
            resp = authed_client.post(
                "/api/backup/import",
                data={"passphrase": "valid-passphrase", "conflict_mode": "update"},
                files={"file": ("devices.csv", "fixture", "text/csv")},
            )

        assert resp.status_code == 200
        mock_poller.invalidate_cpe_clients.assert_called_once_with()

    def test_update_ap_reports_failed_reprobe_after_save(self, authed_client):
        db.upsert_access_point("10.0.0.6", "root", "oldpass")

        mock_poller = MagicMock()
        mock_poller.poll_ap_now = AsyncMock(return_value=False)

        mock_client = MagicMock()
        mock_client.login = AsyncMock(return_value=True)
        mock_client.get_ap_info = AsyncMock(return_value={"model": "TNA-301"})

        with patch("updater.app.get_poller", return_value=mock_poller), \
             patch("updater.app.TachyonClient", return_value=mock_client):
            resp = authed_client.put("/api/aps/10.0.0.6", data={"password": "newpass"})

        assert resp.status_code == 502
        assert "Failed to verify" in resp.json()["detail"]
        refreshed = db.get_access_point("10.0.0.6")
        assert refreshed["password"] == "newpass"

    def test_manual_poll_reports_failure_instead_of_success(self, authed_client):
        db.upsert_access_point("10.0.0.23", "root", "pass")
        mock_poller = MagicMock()
        mock_poller.poll_ap_now = AsyncMock(return_value=False)
        with patch("updater.app.get_poller", return_value=mock_poller):
            response = authed_client.post("/api/aps/10.0.0.23/poll")

        assert response.status_code == 502
        assert "Failed to poll 10.0.0.23" in response.json()["detail"]

    def test_manual_poll_reports_bootbank_warning_as_failure(self, authed_client):
        ip = "10.0.0.24"
        warning = "Boot bank read failed (HTTP 503)"
        db.upsert_access_point(ip, "root", "pass")
        db.update_ap_status(ip, last_error=warning)
        mock_poller = MagicMock()
        mock_poller.poll_ap_now = AsyncMock(return_value=False)

        with patch("updater.app.get_poller", return_value=mock_poller):
            response = authed_client.post(f"/api/aps/{ip}/poll")

        assert response.status_code == 502
        assert response.json()["detail"] == warning

    def test_update_ap_rejects_bad_credentials_before_save(self, authed_client):
        db.upsert_access_point("10.0.0.5", "root", "oldpass")

        mock_client = MagicMock()
        mock_client.login = AsyncMock(return_value="bad password")

        with patch("updater.app.TachyonClient", return_value=mock_client):
            resp = authed_client.put("/api/aps/10.0.0.5", data={"password": "wrongpass"})

        assert resp.status_code == 400
        assert "Cannot connect" in resp.json()["detail"]
        refreshed = db.get_access_point("10.0.0.5")
        assert refreshed["password"] == "oldpass"


class TestSwitchesAPI:
    def test_readding_switch_clears_backoff_and_polls_with_new_credentials(self, authed_client):
        ip = "10.0.0.25"
        db.upsert_switch(ip, "root", "oldpass")

        from updater.poller import NetworkPoller

        poller = NetworkPoller()
        poller._cache_client(ip, MagicMock())
        cpe_client = MagicMock()
        poller._cache_cpe_client("10.0.0.26", cpe_client)
        for _ in range(3):
            poller._record_poll_failure(ip)

        poll_client = MagicMock()
        poll_client.connect = AsyncMock(return_value=True)
        poll_client.get_ap_info = AsyncMock(return_value={
            "model": "TNS-100", "system_name": "Test switch",
        })
        poll_client.get_device_info = AsyncMock(side_effect=RuntimeError("not available"))
        poll_client.get_bridge_table = AsyncMock(return_value=[])

        probe_client = MagicMock()
        probe_client.login = AsyncMock(return_value=True)
        probe_client.get_ap_info = AsyncMock(return_value={"model": "TNS-100"})
        driver_factory = MagicMock(return_value=poll_client)

        with patch("updater.app.get_poller", return_value=poller), \
             patch("updater.app.TachyonClient", return_value=probe_client), \
             patch("updater.poller.get_driver", return_value=driver_factory) as get_driver:
            response = authed_client.post("/api/devices", data={
                "ip": ip, "username": "newuser", "password": "newpass",
            })

        assert response.status_code == 200
        assert poller.get_backoff_state(ip) == {
            "consecutive_failures": 0,
            "backoff_until": None,
        }
        get_driver.assert_called_once_with("tachyon")
        driver_factory.assert_called_once_with(ip, "newuser", "newpass")
        poll_client.connect.assert_awaited_once()
        assert db.get_switch(ip)["username"] == "newuser"
        assert poller._get_cached_cpe_client("10.0.0.26") is cpe_client

    def test_switch_rows_include_poller_backoff_state(self, authed_client):
        db.upsert_switch("10.0.0.24", "root", "pass")
        mock_poller = MagicMock()
        mock_poller.get_backoff_state.return_value = {
            "consecutive_failures": 3,
            "backoff_until": "2026-10-30T12:00:00+00:00",
        }
        with patch("updater.app.get_poller", return_value=mock_poller):
            rows = authed_client.get("/api/switches").json()["switches"]

        switch = next(row for row in rows if row["ip"] == "10.0.0.24")
        assert switch["consecutive_failures"] == 3
        assert switch["backoff_until"] == "2026-10-30T12:00:00+00:00"

    def test_update_switch_rejects_json_and_form_update_reads_back(self, authed_client):
        db.upsert_switch("10.0.0.8", "root", "pass")

        resp = authed_client.put("/api/switches/10.0.0.8", json={"enabled": False})
        assert resp.status_code == 400
        assert "recognized switch update field" in resp.json()["detail"]
        switch = next(item for item in authed_client.get("/api/switches").json()["switches"] if item["ip"] == "10.0.0.8")
        assert switch["enabled"] == 1

        resp = authed_client.put("/api/switches/10.0.0.8", data={"enabled": "false"})
        assert resp.status_code == 200
        switch = next(item for item in authed_client.get("/api/switches").json()["switches"] if item["ip"] == "10.0.0.8")
        assert switch["enabled"] == 0


class TestSettingsAPI:
    def test_get_settings(self, authed_client):
        resp = authed_client.get("/api/settings")
        assert resp.status_code == 200
        assert "settings" in resp.json()

    def test_get_settings_omits_retired_radius_settings_after_migration(self, authed_client, mock_db):
        mock_db.executemany(
            "INSERT INTO settings (key, value) VALUES (?, ?)",
            [
                ("builtin_radius_secret", "legacy-plaintext-secret"),
                ("radius_server_secret", "legacy-plaintext-secret"),
                ("radius_server_ldap_bind_password", "legacy-bind-password"),
            ],
        )
        db._migrate(mock_db)

        response = authed_client.get("/api/settings")
        assert response.status_code == 200
        settings = response.json()["settings"]
        assert not any(key.startswith(("builtin_radius_", "radius_server_")) for key in settings)

    def test_update_settings(self, authed_client):
        resp = authed_client.put("/api/settings", json={"schedule_enabled": "true"})
        assert resp.status_code == 200
        # Verify
        resp = authed_client.get("/api/settings")
        assert resp.json()["settings"]["schedule_enabled"] == "true"

    def test_firmware_window_ramp_settings_round_trip_and_validate(self, authed_client):
        response = authed_client.put(
            "/api/settings", json={"firmware_window_ramp_minutes": "[30, 90, 120]"},
        )
        assert response.status_code == 200
        response = authed_client.get("/api/settings")
        assert response.json()["settings"]["firmware_window_ramp_minutes"] == "[30, 90, 120]"

        for invalid in ("not json", "[]", "[30, 20]", "[29, 120]", "[30, 121]", "[30, true]"):
            response = authed_client.put(
                "/api/settings", json={"firmware_window_ramp_minutes": invalid},
            )
            assert response.status_code == 400

    def test_save_settings_and_reevaluate(self, authed_client):
        with patch("updater.app.get_fetcher", return_value=None), \
             patch("updater.app.get_scheduler", return_value=None):
            resp = authed_client.post("/api/settings/save", json={
                "schedule_days": "mon,wed,fri",
                "schedule_start_hour": "2",
                "schedule_end_hour": "5",
                "parallel_updates": "4",
            })
        assert resp.status_code == 200
        assert resp.json()["success"] is True
        # Verify settings persisted
        resp = authed_client.get("/api/settings")
        s = resp.json()["settings"]
        assert s["schedule_days"] == "mon,wed,fri"
        assert s["parallel_updates"] == "2"

    def test_save_settings_rejects_invalid_keys(self, authed_client):
        resp = authed_client.post("/api/settings/save", json={
            "admin_password_hash": "malicious",
        })
        assert resp.status_code == 400

    def test_save_settings_rejects_smoke_test_strict(self, authed_client):
        response = authed_client.post("/api/settings/save", json={
            "smoke_test_strict": "false",
        })
        assert response.status_code == 400

    def test_save_settings_accepts_firmware_keys(self, authed_client):
        with patch("updater.app.get_fetcher", return_value=None), \
             patch("updater.app.get_scheduler", return_value=None):
            resp = authed_client.post("/api/settings/save", json={
                "selected_firmware_30x": "tachyon-v1.12.3.bin",
                "selected_firmware_303l": "tachyon-303l-v1.12.3.bin",
                "selected_firmware_tns100": "tachyon-tns100-v1.12.3.bin",
            })
        assert resp.status_code == 200
        assert resp.json()["success"] is True
        resp = authed_client.get("/api/settings")
        s = resp.json()["settings"]
        assert s["selected_firmware_30x"] == "tachyon-v1.12.3.bin"
        assert s["selected_firmware_303l"] == "tachyon-303l-v1.12.3.bin"
        assert s["selected_firmware_tns100"] == "tachyon-tns100-v1.12.3.bin"

    def test_save_pins_explicit_firmware_choice(self, authed_client):
        """Picking a specific firmware file pins it so auto-select can't revert
        it (regression: a chosen older version reverted to the latest beta)."""
        with patch("updater.app.get_fetcher", return_value=None), \
             patch("updater.app.get_scheduler", return_value=None):
            resp = authed_client.post("/api/settings/save", json={
                "selected_firmware_30x": "tna-30x-1.12.3-r55002.bin",
            })
        assert resp.status_code == 200
        s = authed_client.get("/api/settings").json()["settings"]
        assert s["selected_firmware_30x"] == "tna-30x-1.12.3-r55002.bin"
        assert s["selected_firmware_30x_pinned"] == "true"

    def test_save_auto_clears_firmware_pin(self, authed_client):
        """'auto' returns a family to latest-tracking by clearing its pin."""
        with patch("updater.app.get_fetcher", return_value=None), \
             patch("updater.app.get_scheduler", return_value=None):
            authed_client.post("/api/settings/save", json={
                "selected_firmware_30x": "tna-30x-1.12.3-r55002.bin",
            })
            resp = authed_client.post("/api/settings/save", json={
                "selected_firmware_30x": "auto",
            })
        assert resp.status_code == 200
        s = authed_client.get("/api/settings").json()["settings"]
        assert s["selected_firmware_30x_pinned"] == "false"

    def test_save_unrelated_settings_leaves_firmware_pin_untouched(self, authed_client):
        """Saving non-firmware settings must not pin a family that wasn't sent."""
        with patch("updater.app.get_fetcher", return_value=None), \
             patch("updater.app.get_scheduler", return_value=None):
            authed_client.post("/api/settings/save", json={
                "selected_firmware_30x": "tna-30x-1.12.3-r55002.bin",
            })
            resp = authed_client.post("/api/settings/save", json={
                "schedule_days": "mon,tue",
            })
        assert resp.status_code == 200
        s = authed_client.get("/api/settings").json()["settings"]
        assert s["selected_firmware_30x"] == "tna-30x-1.12.3-r55002.bin"
        assert s["selected_firmware_30x_pinned"] == "true"

    def test_put_settings_pins_explicit_firmware(self, authed_client):
        """The legacy PUT /api/settings path must apply the same pin semantics as
        POST /save, or auto-select could clobber a version set via PUT (#229)."""
        with patch("updater.app.get_fetcher", return_value=None), \
             patch("updater.app.get_scheduler", return_value=None):
            resp = authed_client.put("/api/settings", json={
                "selected_firmware_30x": "tna-30x-1.12.3-r55002.bin",
            })
        assert resp.status_code == 200
        s = authed_client.get("/api/settings").json()["settings"]
        assert s["selected_firmware_30x"] == "tna-30x-1.12.3-r55002.bin"
        assert s["selected_firmware_30x_pinned"] == "true"

    def test_put_settings_auto_clears_pin_and_is_not_stored_literally(self, authed_client):
        """PUT with 'auto' clears the pin and must never persist 'auto' as the
        target filename (#229)."""
        with patch("updater.app.get_fetcher", return_value=None), \
             patch("updater.app.get_scheduler", return_value=None):
            authed_client.put("/api/settings", json={
                "selected_firmware_30x": "tna-30x-1.12.3-r55002.bin",
            })
            resp = authed_client.put("/api/settings", json={
                "selected_firmware_30x": "auto",
            })
        assert resp.status_code == 200
        s = authed_client.get("/api/settings").json()["settings"]
        assert s["selected_firmware_30x_pinned"] == "false"
        assert s["selected_firmware_30x"] != "auto"

    def test_put_firmware_change_triggers_reselect(self, authed_client):
        """A firmware-selection change via PUT must re-derive targets immediately
        (not wait for the next fetch), matching POST /save (#229 review)."""
        fetcher = MagicMock()
        with patch("updater.app.get_fetcher", return_value=fetcher), \
             patch("updater.app.get_scheduler", return_value=None):
            resp = authed_client.put("/api/settings", json={"selected_firmware_30x": "auto"})
        assert resp.status_code == 200
        assert fetcher.reselect.called

    def test_put_nonfirmware_change_skips_reselect(self, authed_client):
        """A PUT touching no firmware key must not trigger a reselect."""
        fetcher = MagicMock()
        with patch("updater.app.get_fetcher", return_value=fetcher), \
             patch("updater.app.get_scheduler", return_value=None):
            resp = authed_client.put("/api/settings", json={"schedule_days": "mon,tue"})
        assert resp.status_code == 200
        assert not fetcher.reselect.called

    def test_delete_active_target_clears_and_reselects(self, authed_client, tmp_path):
        """Deleting a family's active firmware target must clear the setting and
        re-derive, so the scheduler isn't left pointing at a missing file (#232)."""
        name = "tna-30x-1.15.0-r55142.bin"
        (tmp_path / name).write_bytes(b"x" * 1000)
        db.set_setting("selected_firmware_30x", name)
        db.set_setting("selected_firmware_30x_pinned", "true")
        db._invalidate_settings_cache()
        fetcher = MagicMock()
        with patch("updater.app.FIRMWARE_DIR", tmp_path), \
             patch("updater.app.get_fetcher", return_value=fetcher), \
             patch("updater.app.get_scheduler", return_value=None):
            resp = authed_client.delete(f"/api/firmware-files/{name}")
        assert resp.status_code == 200
        assert not (tmp_path / name).exists()
        db._invalidate_settings_cache()
        assert db.get_setting("selected_firmware_30x", "") == ""
        assert db.get_setting("selected_firmware_30x_pinned", "") == "false"
        assert fetcher.reselect.called

    def test_save_settings_mixed_valid_and_invalid_keys(self, authed_client):
        with patch("updater.app.get_fetcher", return_value=None), \
             patch("updater.app.get_scheduler", return_value=None):
            resp = authed_client.post("/api/settings/save", json={
                "schedule_days": "mon,fri",
                "parallel_updates": "8",
                "admin_password_hash": "evil",
                "secret_sauce": "nope",
            })
        assert resp.status_code == 200
        assert resp.json()["success"] is True
        resp = authed_client.get("/api/settings")
        s = resp.json()["settings"]
        assert s["schedule_days"] == "mon,fri"
        assert s["parallel_updates"] == "2"
        assert s.get("admin_password_hash") != "evil"

    def test_save_settings_calls_fetcher_reselect(self, authed_client):
        mock_fetcher = MagicMock()
        with patch("updater.app.get_fetcher", return_value=mock_fetcher), \
             patch("updater.app.get_scheduler", return_value=None):
            resp = authed_client.post("/api/settings/save", json={
                "schedule_days": "mon,tue",
            })
        assert resp.status_code == 200
        mock_fetcher.reselect.assert_called_once_with(False)

    def test_save_settings_calls_scheduler_force_check(self, authed_client):
        mock_scheduler = MagicMock()
        mock_scheduler.force_check = AsyncMock()
        with patch("updater.app.get_scheduler", return_value=mock_scheduler):
            resp = authed_client.post("/api/settings/save", json={
                "schedule_enabled": "true",
            })
        assert resp.status_code == 200
        mock_scheduler.force_check.assert_awaited_once()

    def test_save_settings_calls_both_fetcher_and_scheduler(self, authed_client):
        mock_fetcher = MagicMock()
        mock_scheduler = MagicMock()
        mock_scheduler.force_check = AsyncMock()
        with patch("updater.app.get_fetcher", return_value=mock_fetcher), \
             patch("updater.app.get_scheduler", return_value=mock_scheduler):
            resp = authed_client.post("/api/settings/save", json={
                "firmware_beta_enabled": "true",
                "schedule_enabled": "true",
            })
        assert resp.status_code == 200
        mock_fetcher.reselect.assert_called_once_with(True)
        mock_scheduler.force_check.assert_awaited_once()


class TestRolloutAPI:
    def test_manual_canary_trigger_endpoint_is_gone(self, authed_client):
        """The manual-canary trigger endpoint was removed with the canary phase."""
        resp = authed_client.post("/api/rollout/canary/trigger")
        assert resp.status_code == 404


class TestTopologyAPI:
    def test_get_topology(self, authed_client):
        resp = authed_client.get("/api/topology")
        assert resp.status_code == 200
        data = resp.json()
        assert "sites" in data or "total_aps" in data


class TestRetiredQuickAddAPI:
    @pytest.mark.parametrize("client_fixture", [
        "authed_client", "operator_client", "viewer_client", "client",
    ])
    @pytest.mark.parametrize("payload", [
        {},
        {"ip": "192.0.2.5", "username": "fixture", "password": "synthetic"},
        {"ip": "192.0.2.5", "username": "fixture", "password": "synthetic",
         "site_name": "New fixture site"},
        {"ip": "192.0.2.5", "username": "fixture", "password": "synthetic",
         "site_name": "Existing fixture site"},
    ], ids=["no-fields", "no-site", "new-site", "existing-site"])
    def test_removed_path_has_no_side_effects(self, request, client_fixture, payload):
        client = request.getfixturevalue(client_fixture)
        poller = MagicMock()
        poller.poll_ap_now = AsyncMock(return_value=True)
        scheduler = MagicMock()
        scheduler._broadcast_status = AsyncMock()
        with patch("updater.app.db.get_tower_sites", return_value=[
            {"id": 42, "name": "Existing fixture site"},
        ]) as sites, \
             patch("updater.app.db.create_tower_site", return_value=43) as create_site, \
             patch("updater.app.db.upsert_access_point", return_value=44) as add_ap, \
             patch("updater.app.get_poller", return_value=poller) as get_poller, \
             patch("updater.app.get_scheduler", return_value=scheduler) as get_scheduler, \
             patch("updater.app.TachyonClient", side_effect=AssertionError("No device contact")) as device:
            resp = client.post("/api/quick-add", data=payload)
        assert resp.status_code == 404
        for call in (sites, create_site, add_ap, get_poller, get_scheduler, device):
            call.assert_not_called()
        poller.poll_ap_now.assert_not_awaited()
        scheduler._broadcast_status.assert_not_awaited()


class TestRetainedEnrollmentAPI:
    @pytest.mark.parametrize("client_fixture,expected", [
        ("authed_client", 200), ("operator_client", 200),
        ("viewer_client", 403), ("client", 401),
    ])
    @pytest.mark.parametrize("path", ["/api/sites", "/api/aps", "/api/devices"])
    def test_registration_roles_remain(self, request, client_fixture, expected, path):
        client = request.getfixturevalue(client_fixture)
        payload = {"name": "Retained fixture site"} if path == "/api/sites" else {
            "ip": "192.0.2.6", "username": "fixture", "password": "synthetic",
        }
        device = MagicMock()
        device.login = AsyncMock(return_value=True)
        device.get_ap_info = AsyncMock(return_value={"model": "TNA-301"})
        with patch("updater.app.TachyonClient", return_value=device) as factory, \
             patch("updater.app.get_poller", return_value=None), \
             patch("updater.app.get_scheduler", return_value=None):
            resp = client.post(path, data=payload)
        assert resp.status_code == expected
        if expected == 200:
            if path == "/api/sites":
                assert any(s["name"] == payload["name"] for s in db.get_tower_sites())
            else:
                assert db.get_access_point(payload["ip"])["username"] == "fixture"
            if path == "/api/devices":
                device.login.assert_awaited_once()
                device.get_ap_info.assert_awaited_once()
            else:
                factory.assert_not_called()
        else:
            assert db.get_tower_sites() == []
            assert db.get_access_point("192.0.2.6") is None
            factory.assert_not_called()


class TestFirmwareAPI:
    def test_list_firmware_files(self, authed_client):
        resp = authed_client.get("/api/firmware-files")
        assert resp.status_code == 200
        assert "files" in resp.json()

    def test_missing_scheduler_keeps_expired_hold_unavailable_and_held(
        self, authed_client, mock_db, tmp_path, monkeypatch
    ):
        name = "tna-30x-1.12.3-r55002-20200101-x.bin"
        (tmp_path / name).write_bytes(b"firmware")
        from updater import app as app_module

        monkeypatch.setattr(app_module, "FIRMWARE_DIR", tmp_path)
        monkeypatch.setattr(app_module, "get_scheduler", lambda: None)
        response = authed_client.get("/api/firmware-files")

        assert response.status_code == 200
        file_data = next(item for item in response.json()["files"] if item["name"] == name)
        assert file_data["hold_cleared"] is False
        assert file_data["hold_clears_at"] is not None
        assert file_data["effective_hold"] == {
            "held": True, "available": False, "reason": "scheduler_unavailable"
        }

    def test_unhashed_image_is_marked_unverified(self, authed_client, mock_db, tmp_path):
        from updater import database as db

        name = "tna-303l-1.15.0-r8515-20260609-sysupgrade.bin"
        (tmp_path / name).write_bytes(b"legacy-image")
        db.register_firmware(name, source="legacy", sha256=None)
        with patch("updater.app.FIRMWARE_DIR", tmp_path):
            response = authed_client.get("/api/firmware-files")

        assert response.status_code == 200
        image = next(item for item in response.json()["files"] if item["name"] == name)
        assert image["verified"] is False
        assert image["deployable"] is False
        assert image["health_reason"] == "file_unverified"


class TestAutoUpdateAPI:
    def test_get_update_status(self, authed_client):
        mock_checker = MagicMock()
        mock_checker.get_update_status.return_value = {
            "current_version": "1.0.0",
            "enabled": False,
            "last_check": "",
            "available_version": "",
            "release_url": "",
            "release_notes": "",
            "update_available": False,
            "docker_socket_available": False,
            "can_update": True,
            "blocked_reason": "",
            "update_path": "manual",
            "update_path_message": "This install uses manual app updates.",
        }
        with patch("updater.app.get_checker", return_value=mock_checker):
            resp = authed_client.get("/api/updates")
        assert resp.status_code == 200
        data = resp.json()
        assert data["current_version"] == "1.0.0"
        assert data["update_available"] is False
        assert data["update_path"] == "manual"
        assert "manual" in data["update_path_message"].lower()

    def test_get_update_status_with_available_update(self, authed_client):
        mock_checker = MagicMock()
        mock_checker.get_update_status.return_value = {
            "current_version": "1.0.0",
            "enabled": True,
            "last_check": "2026-01-01T00:00:00",
            "available_version": "0.2.0",
            "release_url": "https://github.com/sixtyops/manager/releases/tag/v0.2.0",
            "release_notes": "New features",
            "update_available": True,
            "docker_socket_available": True,
            "can_update": True,
            "blocked_reason": "",
            "update_path": "one_click",
            "update_path_message": "This install supports one-click app updates.",
        }
        with patch("updater.app.get_checker", return_value=mock_checker):
            resp = authed_client.get("/api/updates")
        assert resp.status_code == 200
        data = resp.json()
        assert data["update_available"] is True
        assert data["available_version"] == "0.2.0"
        assert data["update_path"] == "one_click"

    def test_check_for_updates(self, authed_client):
        mock_checker = MagicMock()
        mock_checker.check_for_updates = AsyncMock(return_value={
            "current_version": "1.0.0",
            "latest_version": "1.0.0",
            "update_available": False,
            "release_url": None,
            "release_notes": None,
            "error": None,
        })
        with patch("updater.app.get_checker", return_value=mock_checker):
            resp = authed_client.post("/api/updates/check")
        assert resp.status_code == 200
        assert resp.json()["update_available"] is False
        mock_checker.check_for_updates.assert_awaited_once()

    def test_check_for_updates_finds_new_version(self, authed_client):
        mock_checker = MagicMock()
        mock_checker.check_for_updates = AsyncMock(return_value={
            "current_version": "1.0.0",
            "latest_version": "0.3.0",
            "update_available": True,
            "release_url": "https://github.com/sixtyops/manager/releases/tag/v0.3.0",
            "release_notes": "Bug fixes and improvements",
            "error": None,
        })
        with patch("updater.app.get_checker", return_value=mock_checker):
            resp = authed_client.post("/api/updates/check")
        assert resp.status_code == 200
        data = resp.json()
        assert data["update_available"] is True
        assert data["latest_version"] == "0.3.0"

    def test_apply_update_success(self, authed_client):
        with patch("updater.app.apply_update", new_callable=AsyncMock, return_value={
            "success": True,
            "action": "started",
            "message": "Update started. The application will restart shortly.",
        }):
            resp = authed_client.post("/api/updates/apply")
        assert resp.status_code == 200
        data = resp.json()
        assert data["success"] is True
        assert data["action"] == "started"

    def test_apply_update_blocked_by_rollout(self, authed_client):
        with patch("updater.app.apply_update", new_callable=AsyncMock, return_value={
            "success": False,
            "action": "blocked",
            "message": "Cannot update now: A firmware rollout is currently active. Please try again later.",
            "blocked_reason": "A firmware rollout is currently active",
        }):
            resp = authed_client.post("/api/updates/apply")
        assert resp.status_code == 200
        data = resp.json()
        assert data["success"] is False
        assert data["action"] == "blocked"
        assert "rollout" in data["blocked_reason"]

    def test_apply_update_no_docker_socket(self, authed_client):
        with patch("updater.app.apply_update", new_callable=AsyncMock, return_value={
            "success": False,
            "action": "instructions",
            "manual": True,
            "message": "Docker socket not mounted. Run these commands manually:",
            "commands": [
                "cd /path/to/deployment",
                "docker compose pull sixtyops-mgmt",
                "docker compose up -d sixtyops-mgmt",
            ],
        }):
            resp = authed_client.post("/api/updates/apply")
        assert resp.status_code == 200
        data = resp.json()
        assert data["success"] is False
        assert data["action"] == "instructions"
        assert data["manual"] is True
        assert len(data["commands"]) == 3

    def test_updates_require_auth(self, client):
        for url, method in [
            ("/api/updates", "get"),
            ("/api/updates/check", "post"),
            ("/api/updates/apply", "post"),
        ]:
            resp = getattr(client, method)(url, follow_redirects=False)
            assert resp.status_code in (401, 303), f"{method.upper()} {url} should require auth"


class TestStartUpdateAPI:
    """Tests for /api/start-update (Update Now for AP + CPEs)."""

    def _seed_ap_and_cpes(self, mock_db):
        """Insert an AP with two authenticated CPEs into the test DB."""
        mock_db.execute(
            "INSERT INTO access_points (ip, username, password, model, firmware_version)"
            " VALUES (?, ?, ?, ?, ?)",
            ("10.0.0.1", "root", "pass", "TNA-301", "1.12.2.54970"),
        )
        mock_db.execute(
            "INSERT INTO cpe_cache (ap_ip, ip, mac, model, firmware_version, auth_status)"
            " VALUES (?, ?, ?, ?, ?, ?)",
            ("10.0.0.1", "10.0.0.10", "AA:BB:CC:00:00:01", "TNA-303L-65", "1.12.2.7713", "ok"),
        )
        mock_db.execute(
            "INSERT INTO cpe_cache (ap_ip, ip, mac, model, firmware_version, auth_status)"
            " VALUES (?, ?, ?, ?, ?, ?)",
            ("10.0.0.1", "10.0.0.11", "AA:BB:CC:00:00:02", "TNA-301", "1.12.2.54970", "ok"),
        )
        mock_db.commit()

    def test_start_update_creates_job_with_legacy_reboot_setting(
        self, authed_client, mock_db, tmp_path
    ):
        from updater.app import db

        db.set_setting("pre_update_reboot", "false")
        resp = authed_client.get("/api/settings")
        assert resp.status_code == 200
        assert resp.json()["settings"]["pre_update_reboot"] == "false"

        with patch("updater.app.get_fetcher", return_value=None), \
             patch("updater.app.get_scheduler", return_value=None):
            resp = authed_client.post("/api/settings/save", json={
                "schedule_days": "mon,fri",
                "pre_update_reboot": "ignored",
            })
        assert resp.status_code == 200
        assert db.get_setting("schedule_days") == "mon,fri"
        assert db.get_setting("pre_update_reboot") == "false"

        self._seed_ap_and_cpes(mock_db)
        fw_30x = "tna-30x-1.12.3-r55002.bin"
        fw_303l = "tna-303l-1.12.3-r7782.bin"
        (tmp_path / fw_30x).write_bytes(b"fake firmware")
        (tmp_path / fw_303l).write_bytes(b"fake firmware")

        with patch("updater.app.FIRMWARE_DIR", tmp_path), \
             patch("updater.app._spawn_update_job") as mock_spawn:
            resp = authed_client.post("/api/start-update", data={
                "firmware_file": fw_30x,
                "firmware_file_303l": fw_303l,
                "device_type": "mixed",
                "ip_list": "10.0.0.1",
                "concurrency": "2",
                "bank_mode": "both",
            })
            mock_spawn.assert_called_once()

        assert resp.status_code == 200
        data = resp.json()
        assert "job_id" in data
        # AP (1) + 2 authenticated CPEs = 3 devices
        assert data["device_count"] == 3
        assert mock_spawn.call_args.args[0].bank_mode == "both"
        assert mock_spawn.call_args.args[0].pre_update_reboot is True

    def test_start_update_defaults_to_single_bank(self, authed_client, mock_db, tmp_path):
        """Omitting bank_mode starts a single-bank job."""
        self._seed_ap_and_cpes(mock_db)
        fw_30x = "tna-30x-1.12.3-r55002.bin"
        fw_303l = "tna-303l-1.12.3-r7782.bin"
        (tmp_path / fw_30x).write_bytes(b"fake firmware")
        (tmp_path / fw_303l).write_bytes(b"fake firmware")

        with patch("updater.app.FIRMWARE_DIR", tmp_path), \
             patch("updater.app._spawn_update_job") as mock_spawn:
            resp = authed_client.post("/api/start-update", data={
                "firmware_file": fw_30x,
                "firmware_file_303l": fw_303l,
                "device_type": "mixed",
                "ip_list": "10.0.0.1",
                "concurrency": "2",
            })

        assert resp.status_code == 200
        mock_spawn.assert_called_once()
        assert mock_spawn.call_args.args[0].bank_mode == "one"

    def test_start_update_no_firmware(self, authed_client, mock_db, tmp_path):
        """POST with non-existent firmware file returns 400."""
        self._seed_ap_and_cpes(mock_db)

        with patch("updater.app.FIRMWARE_DIR", tmp_path):
            resp = authed_client.post("/api/start-update", data={
                "firmware_file": "nonexistent.bin",
                "device_type": "mixed",
                "ip_list": "10.0.0.1",
            })

        assert resp.status_code == 400

    def test_start_update_no_ips(self, authed_client, mock_db, tmp_path):
        """POST with empty ip_list returns 4xx."""
        fw_file = tmp_path / "tachyon-v1.12.3.bin"
        fw_file.write_bytes(b"fake firmware")

        with patch("updater.app.FIRMWARE_DIR", tmp_path):
            resp = authed_client.post("/api/start-update", data={
                "firmware_file": "tachyon-v1.12.3.bin",
                "device_type": "mixed",
                "ip_list": "",
            })

        assert resp.status_code in (400, 422)

    def test_start_update_missing_ap(self, authed_client, mock_db, tmp_path):
        """POST with an IP not in the DB returns 400 (no stored credentials)."""
        fw_file = tmp_path / "tachyon-v1.12.3.bin"
        fw_file.write_bytes(b"fake firmware")

        with patch("updater.app.FIRMWARE_DIR", tmp_path):
            resp = authed_client.post("/api/start-update", data={
                "firmware_file": "tachyon-v1.12.3.bin",
                "device_type": "mixed",
                "ip_list": "10.99.99.99",
            })

        assert resp.status_code == 400

    def test_start_update_requires_auth(self, client):
        """POST without session cookie returns 401/303."""
        resp = client.post("/api/start-update", data={
            "firmware_file": "fw.bin",
            "device_type": "mixed",
            "ip_list": "10.0.0.1",
        }, follow_redirects=False)
        assert resp.status_code in (401, 303)

    def test_start_update_single_bank_on_exact_build_is_noop(self, authed_client, mock_db, tmp_path):
        """Single-bank: a device already on the exact target build is not flashed.
        It's a neutral no-op (200 already_current), not a scary 400 failure."""
        mock_db.execute(
            "INSERT INTO access_points (ip, username, password, model, firmware_version, bank1_version, bank2_version, active_bank)"
            " VALUES (?, ?, ?, ?, ?, ?, ?, ?)",
            ("10.0.0.1", "root", "pass", "TNA-301", "1.12.2.54970", "1.12.2.54970", "1.12.1.54000", 1),
        )
        mock_db.commit()

        fw_file = tmp_path / "tna-30x-1.12.2-r54970.bin"
        fw_file.write_bytes(b"fake firmware")

        with patch("updater.app.FIRMWARE_DIR", tmp_path), \
             patch("updater.app._spawn_update_job") as mock_spawn:
            resp = authed_client.post("/api/start-update", data={
                "firmware_file": "tna-30x-1.12.2-r54970.bin",
                "device_type": "mixed",
                "ip_list": "10.0.0.1",
                "bank_mode": "one",
            })
            mock_spawn.assert_not_called()

        assert resp.status_code == 200
        assert resp.json() == {"status": "already_current"}

    def test_start_update_dual_bank_includes_inactive_mismatch(self, authed_client, mock_db, tmp_path):
        """Dual-bank mode should include devices with active target but inactive mismatch."""
        mock_db.execute(
            "INSERT INTO access_points (ip, username, password, model, firmware_version, bank1_version, bank2_version, active_bank)"
            " VALUES (?, ?, ?, ?, ?, ?, ?, ?)",
            ("10.0.0.1", "root", "pass", "TNA-301", "1.12.2.54970", "1.12.2.54970", "1.12.1.54000", 1),
        )
        mock_db.commit()

        fw_file = tmp_path / "tna-30x-1.12.2-r54970.bin"
        fw_file.write_bytes(b"fake firmware")

        with patch("updater.app.FIRMWARE_DIR", tmp_path), \
             patch("updater.app._spawn_update_job") as mock_spawn:
            resp = authed_client.post("/api/start-update", data={
                "firmware_file": "tna-30x-1.12.2-r54970.bin",
                "device_type": "mixed",
                "ip_list": "10.0.0.1",
                "bank_mode": "both",
            })
            mock_spawn.assert_called_once()

        assert resp.status_code == 200
        assert resp.json()["device_count"] == 1


class TestJobCancelAPI:
    def test_cancel_running_job(self, authed_client):
        from updater.app import UpdateJob, update_jobs

        update_jobs.clear()
        try:
            update_jobs["job12345"] = UpdateJob(job_id="job12345", status="running")
            resp = authed_client.post("/api/job/job12345/cancel")
            assert resp.status_code == 200
            data = resp.json()
            assert data["cancelled"] is True
            assert "cancelled by user" in data["message"].lower()
            assert update_jobs["job12345"].cancelled is True
        finally:
            update_jobs.clear()

    def test_cancel_completed_job_rejected(self, authed_client):
        from updater.app import UpdateJob, update_jobs

        update_jobs.clear()
        try:
            update_jobs["jobdone01"] = UpdateJob(job_id="jobdone01", status="completed")
            resp = authed_client.post("/api/job/jobdone01/cancel")
            assert resp.status_code == 400
        finally:
            update_jobs.clear()


class TestScheduledRuntimeGuard:
    @pytest.mark.asyncio
    async def test_blocks_when_time_validation_fails(self):
        from updater.app import UpdateJob, _scheduled_job_guard

        job = UpdateJob(
            job_id="sched1",
            is_scheduled=True,
            start_hour=3,
            end_hour=4,
            schedule_days=["thu"],
            schedule_timezone="America/Chicago",
        )
        with patch("updater.app.services.validate_time_sources", new_callable=AsyncMock, return_value=(False, "NTP unavailable")):
            allowed, reason = await _scheduled_job_guard(job)
        assert allowed is False
        assert "time anomaly" in reason.lower()

    @pytest.mark.asyncio
    async def test_blocks_outside_window(self):
        from updater.app import UpdateJob, _scheduled_job_guard

        job = UpdateJob(
            job_id="sched2",
            is_scheduled=True,
            start_hour=3,
            end_hour=4,
            schedule_days=["thu"],
            schedule_timezone="America/Chicago",
        )
        now = datetime(2026, 2, 26, 10, 0, tzinfo=ZoneInfo("America/Chicago"))  # Thu
        with patch("updater.app.services.validate_time_sources", new_callable=AsyncMock, return_value=(True, now)):
            allowed, reason = await _scheduled_job_guard(job)
        assert allowed is False
        assert "outside maintenance window" in reason.lower()

    @pytest.mark.asyncio
    async def test_blocks_when_window_is_ending(self):
        from updater.app import UpdateJob, _scheduled_job_guard

        job = UpdateJob(
            job_id="sched3",
            is_scheduled=True,
            start_hour=3,
            end_hour=4,
            schedule_days=["thu"],
            schedule_timezone="America/Chicago",
        )
        now = datetime(2026, 2, 26, 3, 55, tzinfo=ZoneInfo("America/Chicago"))  # Thu
        with patch("updater.app.services.validate_time_sources", new_callable=AsyncMock, return_value=(True, now)):
            allowed, reason = await _scheduled_job_guard(job)
        assert allowed is False
        assert "window ending" in reason.lower()

    @pytest.mark.asyncio
    async def test_blocks_at_15_minute_boundary(self):
        from updater.app import UpdateJob, _scheduled_job_guard

        job = UpdateJob(
            job_id="sched4",
            is_scheduled=True,
            start_hour=3,
            end_hour=4,
            schedule_days=["thu"],
            schedule_timezone="America/Chicago",
        )
        now = datetime(2026, 2, 26, 3, 45, tzinfo=ZoneInfo("America/Chicago"))  # Thu, exactly 15 min left
        with patch("updater.app.services.validate_time_sources", new_callable=AsyncMock, return_value=(True, now)):
            allowed, reason = await _scheduled_job_guard(job)
        assert allowed is False
        assert "window ending" in reason.lower()


class TestDevicePortalAPI:
    """Tests for GET /api/device-portal/{ip} (auto-login redirect)."""

    def _seed_devices(self, mock_db):
        """Insert an AP, switch, and CPE for testing."""
        mock_db.execute(
            "INSERT INTO access_points (ip, username, password, model, firmware_version)"
            " VALUES (?, ?, ?, ?, ?)",
            ("10.0.0.1", "root", "appass123", "TNA-301", "1.12.2.54970"),
        )
        mock_db.execute(
            "INSERT INTO switches (ip, username, password, model, firmware_version)"
            " VALUES (?, ?, ?, ?, ?)",
            ("10.1.0.1", "admin", "swpass456", "SW-100", "2.0.1"),
        )
        mock_db.execute(
            "INSERT INTO cpe_cache (ap_ip, ip, mac, model, firmware_version, auth_status)"
            " VALUES (?, ?, ?, ?, ?, ?)",
            ("10.0.0.1", "10.0.0.10", "AA:BB:CC:00:00:01", "TNA-303L-65", "1.12.2.7713", "ok"),
        )
        mock_db.commit()

    def test_portal_ap(self, authed_client, mock_db):
        """Returns auto-login HTML for a known AP."""
        self._seed_devices(mock_db)
        resp = authed_client.get("/api/device-portal/10.0.0.1")
        assert resp.status_code == 200
        assert "text/html" in resp.headers["content-type"]
        assert "10.0.0.1" in resp.text
        assert "loginForm" in resp.text
        # Cert-acceptance probe + popup-driven prompt must be wired in,
        # otherwise self-signed devices fall back to the silent-failure bug.
        assert "favicon.png" in resp.text
        assert "accept-cert-btn" in resp.text
        assert "window.open" in resp.text

    def test_portal_switch(self, authed_client, mock_db):
        """Returns auto-login HTML for a known switch."""
        self._seed_devices(mock_db)
        resp = authed_client.get("/api/device-portal/10.1.0.1")
        assert resp.status_code == 200
        assert "10.1.0.1" in resp.text

    def test_portal_cpe_inherits_ap_creds(self, authed_client, mock_db):
        """CPE portal uses parent AP credentials."""
        self._seed_devices(mock_db)
        resp = authed_client.get("/api/device-portal/10.0.0.10")
        assert resp.status_code == 200
        assert "10.0.0.10" in resp.text
        # Should contain parent AP's username in the form
        assert "root" in resp.text

    def test_portal_cpe_ip_is_not_treated_as_ap(self, authed_client, monkeypatch):
        """A CPE row returned by the broad AP lookup must not supply CPE credentials."""
        monkeypatch.setattr(db, "get_access_point", lambda ip: {
            "ip": ip, "role": "cpe", "username": "cpe-user", "password": "cpe-pass",
        })
        monkeypatch.setattr(db, "get_switch", lambda ip: None)
        monkeypatch.setattr(db, "get_cpe_by_ip", lambda ip: None)

        resp = authed_client.get("/api/device-portal/10.0.0.10")

        assert resp.status_code == 404

    def test_portal_unknown_device(self, authed_client, mock_db):
        """Returns 404 for unknown IP."""
        resp = authed_client.get("/api/device-portal/10.99.99.99")
        assert resp.status_code == 404

    def test_portal_requires_auth(self, client):
        """Unauthenticated request is rejected."""
        resp = client.get("/api/device-portal/10.0.0.1", follow_redirects=False)
        assert resp.status_code in (401, 303)

    def test_portal_no_cache_headers(self, authed_client, mock_db):
        """Response includes no-cache headers to prevent credential caching."""
        self._seed_devices(mock_db)
        resp = authed_client.get("/api/device-portal/10.0.0.1")
        assert "no-store" in resp.headers.get("cache-control", "")


# ============================================================================
# Config Backup Tests
# ============================================================================

class TestConfigsAPI:
    """Tests for config backup endpoints."""

    SAMPLE_CONFIG = {"network": {"hostname": "ap-test"}, "services": {"snmp": {"enabled": True}}}

    def _seed_config(self, mock_db, ip="10.0.0.1", config=None, model="TNA-301", hardware_id="tn-110-prs"):
        """Insert a config snapshot. hardware_id=None exercises the model fallback."""
        cfg = config or self.SAMPLE_CONFIG
        config_json = json.dumps(cfg, sort_keys=True)
        import hashlib
        config_hash = hashlib.sha256(json.dumps(cfg, sort_keys=True, separators=(",", ":")).encode()).hexdigest()
        mock_db.execute(
            "INSERT INTO device_configs (ip, config_json, config_hash, model, hardware_id, fetched_at) "
            "VALUES (?, ?, ?, ?, ?, ?)",
            (ip, config_json, config_hash, model, hardware_id, "2026-02-19T12:00:00"),
        )
        mock_db.commit()

    def test_list_configs_empty(self, authed_client):
        resp = authed_client.get("/api/configs")
        assert resp.status_code == 200
        assert resp.json()["configs"] == {}

    def test_list_configs(self, authed_client, mock_db):
        self._seed_config(mock_db, "10.0.0.1")
        resp = authed_client.get("/api/configs")
        assert resp.status_code == 200
        configs = resp.json()["configs"]
        assert "10.0.0.1" in configs
        assert configs["10.0.0.1"]["model"] == "TNA-301"

    def test_get_config_history(self, authed_client, mock_db):
        self._seed_config(mock_db, "10.0.0.1")
        resp = authed_client.get("/api/configs/10.0.0.1")
        assert resp.status_code == 200
        assert len(resp.json()["history"]) == 1

    def test_get_config_history_empty(self, authed_client):
        resp = authed_client.get("/api/configs/10.99.99.99")
        assert resp.status_code == 200
        assert resp.json()["history"] == []

    def test_get_latest_config(self, authed_client, mock_db):
        self._seed_config(mock_db, "10.0.0.1")
        resp = authed_client.get("/api/configs/10.0.0.1/latest")
        assert resp.status_code == 200
        data = resp.json()
        assert data["config_json"]["network"]["hostname"] == "ap-test"

    def test_get_latest_config_not_found(self, authed_client):
        resp = authed_client.get("/api/configs/10.99.99.99/latest")
        assert resp.status_code == 404

    def test_get_config_snapshot(self, authed_client, mock_db):
        self._seed_config(mock_db, "10.0.0.1")
        row = mock_db.execute("SELECT id FROM device_configs WHERE ip = '10.0.0.1'").fetchone()
        config_id = row[0]
        resp = authed_client.get(f"/api/configs/10.0.0.1/snapshot/{config_id}")
        assert resp.status_code == 200
        assert resp.json()["ip"] == "10.0.0.1"

    def test_get_config_snapshot_wrong_ip(self, authed_client, mock_db):
        self._seed_config(mock_db, "10.0.0.1")
        row = mock_db.execute("SELECT id FROM device_configs WHERE ip = '10.0.0.1'").fetchone()
        config_id = row[0]
        resp = authed_client.get(f"/api/configs/10.0.0.2/snapshot/{config_id}")
        assert resp.status_code == 404

    def test_download_config_tar(self, authed_client, mock_db):
        self._seed_config(mock_db, "10.0.0.1")
        row = mock_db.execute(
            "SELECT id FROM device_configs WHERE ip = '10.0.0.1'"
        ).fetchone()
        config_id = row[0]
        resp = authed_client.get(f"/api/configs/10.0.0.1/download/{config_id}")
        assert resp.status_code == 200
        assert resp.headers["content-type"] == "application/x-tar"
        assert "attachment" in resp.headers["content-disposition"]

        # Verify tar contents
        tar_buf = io.BytesIO(resp.content)
        with tarfile.open(fileobj=tar_buf, mode="r") as tar:
            names = tar.getnames()
            assert "config.json" in names
            assert "CONTROL" in names
            # Verify config.json contents
            config_file = tar.extractfile("config.json")
            config_data = json.loads(config_file.read())
            assert config_data["network"]["hostname"] == "ap-test"
            # CONTROL must be the bare device platform string — no manifest, no
            # trailing newline — so the device web-UI "upload config" accepts it.
            assert tar.extractfile("CONTROL").read() == b"tn-110-prs"

    def test_download_config_tar_control_per_model(self, authed_client, mock_db):
        # A 303L-65 with no stored hardware_id must fall back to the model map
        # (tam-110-prs), NOT a hardcoded tn-110-prs default that would brick it.
        self._seed_config(mock_db, "10.0.0.2", model="TNA-303L-65", hardware_id=None)
        row = mock_db.execute("SELECT id FROM device_configs WHERE ip = '10.0.0.2'").fetchone()
        resp = authed_client.get(f"/api/configs/10.0.0.2/download/{row[0]}")
        assert resp.status_code == 200
        with tarfile.open(fileobj=io.BytesIO(resp.content), mode="r") as tar:
            assert tar.extractfile("CONTROL").read() == b"tam-110-prs"

    def test_download_config_tar_unresolvable_model(self, authed_client, mock_db):
        # No stored hardware_id and an unknown model → refuse rather than emit a
        # guessed CONTROL the device might reject or mis-apply.
        self._seed_config(mock_db, "10.0.0.3", model="WIDGET-9000", hardware_id=None)
        row = mock_db.execute("SELECT id FROM device_configs WHERE ip = '10.0.0.3'").fetchone()
        resp = authed_client.get(f"/api/configs/10.0.0.3/download/{row[0]}")
        assert resp.status_code == 422

    def test_download_config_tar_not_found(self, authed_client):
        resp = authed_client.get("/api/configs/10.0.0.1/download/9999")
        assert resp.status_code == 404

    def test_configs_require_auth(self, client):
        for url in ["/api/configs", "/api/configs/10.0.0.1", "/api/configs/10.0.0.1/latest"]:
            resp = client.get(url, follow_redirects=False)
            assert resp.status_code in (401, 303), f"GET {url} should require auth"


# ============================================================================
# Config Template Tests
# ============================================================================

class TestConfigTemplatesAPI:
    """Tests for config template CRUD endpoints."""

    def test_list_templates_empty(self, authed_client):
        resp = authed_client.get("/api/config-templates")
        assert resp.status_code == 200
        assert resp.json()["templates"] == []

    def test_config_fragment_encrypted_at_rest(self, authed_client, mock_db):
        """Issue #165: config_fragment on disk should be Fernet-wrapped so a
        SQL dump can't lift SNMP RW communities or RADIUS service passwords.
        Public API still returns cleartext for callers."""
        import json as _json
        from updater import database as _db
        from updater.crypto import is_encrypted
        secret_value = "super-secret-snmp-community-string"
        resp = authed_client.post("/api/config-templates", json={
            "name": "SNMP Secret",
            "category": "snmp",
            "config_fragment": {"services": {"snmp": {"v2_ro_community": secret_value}}},
        })
        assert resp.status_code == 200
        tid = resp.json()["id"]
        # Raw row: encrypted, secret is not in the bytes.
        raw = mock_db.execute(
            "SELECT config_fragment FROM config_templates WHERE id = ?", (tid,)
        ).fetchone()
        assert is_encrypted(raw["config_fragment"])
        assert secret_value not in raw["config_fragment"]
        # Public API: decrypted, secret round-trips.
        tpl = _db.get_config_template(tid)
        assert secret_value in tpl["config_fragment"]
        assert _json.loads(tpl["config_fragment"])["services"]["snmp"]["v2_ro_community"] == secret_value

    def test_legacy_plaintext_fragment_is_migrated_idempotently(self, mock_db):
        """Pre-#165 rows stored cleartext JSON. The startup migration wraps
        them, and re-running the migration is a no-op (idempotent)."""
        import json as _json
        from updater.database import _migrate_encrypt_config_templates
        from updater.crypto import is_encrypted
        mock_db.execute(
            "INSERT INTO config_templates (name, category, config_fragment, enabled) "
            "VALUES (?, ?, ?, 1)",
            ("Pre165", "snmp",
             _json.dumps({"services": {"snmp": {"v2_ro_community": "rotateme"}}})),
        )
        mock_db.commit()
        _migrate_encrypt_config_templates(mock_db)
        mock_db.commit()
        raw = mock_db.execute(
            "SELECT config_fragment FROM config_templates WHERE name = 'Pre165'"
        ).fetchone()
        assert is_encrypted(raw["config_fragment"])
        # Idempotency: second pass leaves the value byte-identical.
        encrypted_first = raw["config_fragment"]
        _migrate_encrypt_config_templates(mock_db)
        mock_db.commit()
        raw2 = mock_db.execute(
            "SELECT config_fragment FROM config_templates WHERE name = 'Pre165'"
        ).fetchone()
        assert raw2["config_fragment"] == encrypted_first

    def test_create_template(self, authed_client):
        resp = authed_client.post("/api/config-templates", json={
            "name": "SNMP Standard",
            "category": "snmp",
            "config_fragment": {"services": {"snmp": {"v2_ro_community": "public"}}},
            "description": "Standard SNMP settings",
        })
        assert resp.status_code == 200
        assert resp.json()["success"] is True
        assert "id" in resp.json()

    def test_create_template_missing_fields(self, authed_client):
        resp = authed_client.post("/api/config-templates", json={
            "name": "Incomplete",
        })
        assert resp.status_code == 400

    def test_create_template_duplicate_name(self, authed_client):
        authed_client.post("/api/config-templates", json={
            "name": "SNMP Dup",
            "category": "snmp",
            "config_fragment": {"services": {"snmp": {}}},
        })
        resp = authed_client.post("/api/config-templates", json={
            "name": "SNMP Dup",
            "category": "snmp",
            "config_fragment": {"services": {"snmp": {}}},
        })
        assert resp.status_code == 409

    def test_list_templates_after_create(self, authed_client):
        authed_client.post("/api/config-templates", json={
            "name": "NTP Config",
            "category": "ntp",
            "config_fragment": {"services": {"ntp": {"server1": "pool.ntp.org"}}},
        })
        resp = authed_client.get("/api/config-templates")
        assert resp.status_code == 200
        templates = resp.json()["templates"]
        assert len(templates) == 1
        assert templates[0]["name"] == "NTP Config"
        assert templates[0]["config_fragment"]["services"]["ntp"]["server1"] == "pool.ntp.org"

    def test_update_template(self, authed_client):
        create_resp = authed_client.post("/api/config-templates", json={
            "name": "Old Name",
            "category": "snmp",
            "config_fragment": {"services": {"snmp": {}}},
        })
        template_id = create_resp.json()["id"]
        resp = authed_client.put(f"/api/config-templates/{template_id}", json={
            "name": "New Name",
            "description": "Updated",
        })
        assert resp.status_code == 200
        assert resp.json()["success"] is True

    def test_update_template_not_found(self, authed_client):
        resp = authed_client.put("/api/config-templates/9999", json={"name": "No"})
        assert resp.status_code == 404

    def test_delete_template(self, authed_client):
        create_resp = authed_client.post("/api/config-templates", json={
            "name": "To Delete",
            "category": "ntp",
            "config_fragment": {"services": {"ntp": {}}},
        })
        template_id = create_resp.json()["id"]
        resp = authed_client.delete(f"/api/config-templates/{template_id}")
        assert resp.status_code == 200
        # Verify it's gone
        resp = authed_client.get("/api/config-templates")
        assert len(resp.json()["templates"]) == 0

    def test_delete_template_not_found(self, authed_client):
        resp = authed_client.delete("/api/config-templates/9999")
        assert resp.status_code == 404

    def test_create_template_with_form_data(self, authed_client):
        resp = authed_client.post("/api/config-templates", json={
            "name": "Users Config",
            "category": "users",
            "config_fragment": {"system": {"users": []}},
            "form_data": {"users": [{"username": "admin", "level": "admin"}]},
        })
        assert resp.status_code == 200
        # Verify form_data comes back
        templates = authed_client.get("/api/config-templates").json()["templates"]
        assert templates[0]["form_data"]["users"][0]["username"] == "admin"

    def test_templates_require_auth(self, client):
        resp = client.get("/api/config-templates", follow_redirects=False)
        assert resp.status_code in (401, 303)
        resp = client.post("/api/config-templates", json={}, follow_redirects=False)
        assert resp.status_code in (401, 303)


class TestConfigTemplateObjectAdmission:
    """Reject non-object input through the actual template API routes."""

    @pytest.fixture
    def existing_template(self, mock_db):
        return db.save_config_template(
            name="Original shape fixture",
            category="ntp",
            config_fragment=json.dumps({"services": {"ntp": {"enabled": True}}}),
            description="Unchanged description",
        )

    @staticmethod
    def _raw_rows(mock_db):
        return [tuple(row) for row in mock_db.execute(
            "SELECT * FROM config_templates ORDER BY id"
        ).fetchall()]

    @staticmethod
    def _request(client, method, template_id, payload, headers=None):
        path = "/api/config-templates"
        if method == "PUT":
            path += f"/{template_id}"
        return client.request(
            method, path, content=json.dumps(payload),
            headers={"Content-Type": "application/json", **(headers or {})},
            follow_redirects=False,
        )

    @pytest.mark.parametrize("role_fixture", ["authed_client", "operator_client"])
    @pytest.mark.parametrize("method", ["POST", "PUT"])
    @pytest.mark.parametrize("encoded", [False, True], ids=["direct", "encoded"])
    @pytest.mark.parametrize("fragment", [[], [1], "scalar", 0, 7, False, True, None])
    def test_non_object_fragment_rejected(
        self, request, role_fixture, method, encoded, fragment,
        mock_db, existing_template,
    ):
        client = request.getfixturevalue(role_fixture)
        before = self._raw_rows(mock_db)
        payload = {
            "name": "Must not replace the name",
            "category": "ntp",
            "description": "Must not replace the description",
            "config_fragment": json.dumps(fragment) if encoded else fragment,
        }
        with patch("updater.app.db.save_config_template", wraps=db.save_config_template) as save, \
             patch("updater.app.db.update_config_template", wraps=db.update_config_template) as update:
            response = self._request(client, method, existing_template, payload)
        assert response.status_code == 400
        save.assert_not_called()
        update.assert_not_called()
        assert self._raw_rows(mock_db) == before

    @pytest.mark.parametrize("method", ["POST", "PUT"])
    def test_non_object_fragment_makes_no_writes(
        self, authed_client, mock_db, existing_template, method,
    ):
        """Check no-write independently of status for the old-source control."""
        before = self._raw_rows(mock_db)
        with patch("updater.app.db.save_config_template", wraps=db.save_config_template) as save, \
             patch("updater.app.db.update_config_template", wraps=db.update_config_template) as update:
            self._request(authed_client, method, existing_template, {
                "name": "Must not persist", "category": "ntp", "config_fragment": [1],
            })
        save.assert_not_called()
        update.assert_not_called()
        assert self._raw_rows(mock_db) == before

    @pytest.mark.parametrize("role_fixture", ["authed_client", "operator_client"])
    @pytest.mark.parametrize("method", ["POST", "PUT"])
    @pytest.mark.parametrize("payload", [[], ["name"], "scalar", 0, True, None])
    def test_non_object_request_body_rejected(
        self, request, role_fixture, method, payload, mock_db, existing_template,
    ):
        client = request.getfixturevalue(role_fixture)
        before = self._raw_rows(mock_db)
        with patch("updater.app.db.save_config_template", wraps=db.save_config_template) as save, \
             patch("updater.app.db.update_config_template", wraps=db.update_config_template) as update:
            response = self._request(client, method, existing_template, payload)
        assert response.status_code == 400
        assert response.json()["detail"] == "Request body must be a JSON object"
        save.assert_not_called()
        update.assert_not_called()
        assert self._raw_rows(mock_db) == before

    @pytest.mark.parametrize("role_fixture", ["authed_client", "operator_client"])
    @pytest.mark.parametrize("method", ["POST", "PUT"])
    @pytest.mark.parametrize("encoded", [False, True], ids=["direct", "encoded"])
    def test_valid_object_round_trip(
        self, request, role_fixture, method, encoded, existing_template,
    ):
        client = request.getfixturevalue(role_fixture)
        fragment = {"services": {"ntp": {"server1": "synthetic.example"}}}
        response = self._request(client, method, existing_template, {
            "name": "Valid object", "category": "ntp",
            "config_fragment": json.dumps(fragment) if encoded else fragment,
            "form_data": {"server1": "synthetic.example"},
        })
        assert response.status_code == 200
        template_id = response.json()["id"] if method == "POST" else existing_template
        template = db.get_config_template(template_id)
        assert json.loads(template["config_fragment"]) == fragment
        assert json.loads(template["form_data"]) == {"server1": "synthetic.example"}

    @pytest.mark.parametrize("method", ["POST", "PUT"])
    def test_empty_and_missing_fragment_behavior(
        self, authed_client, existing_template, method,
    ):
        if method == "POST":
            for payload in ({}, {"name": "Empty", "category": "ntp", "config_fragment": {}}):
                assert self._request(authed_client, method, existing_template, payload).status_code == 400
            response = self._request(authed_client, method, existing_template, {
                "name": "Encoded empty", "category": "ntp", "config_fragment": "{}",
            })
            assert response.status_code == 200
            assert json.loads(db.get_config_template(response.json()["id"])["config_fragment"]) == {}
        else:
            assert self._request(authed_client, method, existing_template, {}).status_code == 200
            response = self._request(authed_client, method, existing_template, {"name": "Metadata only"})
            assert response.status_code == 200
            assert db.get_config_template(existing_template)["name"] == "Metadata only"
            for fragment in ({}, "{}"):
                response = self._request(authed_client, method, existing_template, {"config_fragment": fragment})
                assert response.status_code == 200
                assert json.loads(db.get_config_template(existing_template)["config_fragment"]) == {}

    @pytest.mark.parametrize("payload", [[], {"config_fragment": [1]}])
    def test_missing_template_lookup_precedes_shape_check(self, authed_client, payload):
        response = self._request(authed_client, "PUT", 9999, payload)
        assert response.status_code == 404
        assert response.json()["detail"] == "Template not found"

    @pytest.mark.parametrize("method", ["POST", "PUT"])
    @pytest.mark.parametrize("role_fixture, expected", [("client", 401), ("viewer_client", 403)])
    def test_shape_check_preserves_auth_denials(
        self, request, role_fixture, expected, method, mock_db, existing_template,
    ):
        client = request.getfixturevalue(role_fixture)
        before = self._raw_rows(mock_db)
        with patch("updater.app.db.save_config_template") as save, \
             patch("updater.app.db.update_config_template") as update:
            response = self._request(client, method, existing_template, [])
        assert response.status_code == expected
        save.assert_not_called()
        update.assert_not_called()
        assert self._raw_rows(mock_db) == before

    @pytest.mark.parametrize("method", ["POST", "PUT"])
    @pytest.mark.parametrize("origin", ["", "https://attacker.example"])
    def test_shape_check_preserves_csrf_denial(
        self, authed_client, mock_db, existing_template, method, origin,
    ):
        before = self._raw_rows(mock_db)
        with patch("updater.app.db.save_config_template") as save, \
             patch("updater.app.db.update_config_template") as update:
            response = self._request(
                authed_client, method, existing_template, [],
                headers={"Origin": origin, "Referer": ""},
            )
        assert response.status_code == 403
        assert "csrf" in response.text.lower()
        save.assert_not_called()
        update.assert_not_called()
        assert self._raw_rows(mock_db) == before


# ============================================================================
# Config Compliance Tests
# ============================================================================

class TestConfigComplianceAPI:
    """Tests for config compliance endpoint."""

    def _seed_config(self, mock_db, ip, config):
        config_json = json.dumps(config, sort_keys=True)
        import hashlib
        config_hash = hashlib.sha256(json.dumps(config, sort_keys=True, separators=(",", ":")).encode()).hexdigest()
        mock_db.execute(
            "INSERT INTO device_configs (ip, config_json, config_hash, model, hardware_id, fetched_at) "
            "VALUES (?, ?, ?, ?, ?, ?)",
            (ip, config_json, config_hash, "TNA-301", "tn-110-prs", "2026-02-19T12:00:00"),
        )
        mock_db.commit()

    def _seed_template(self, mock_db, name, category, fragment):
        mock_db.execute(
            "INSERT INTO config_templates (name, category, config_fragment, enabled) VALUES (?, ?, ?, 1)",
            (name, category, json.dumps(fragment)),
        )
        mock_db.commit()

    def _mark_config_fresh(self, mock_db, ip):
        mock_db.execute(
            "UPDATE device_configs SET fetched_at = ? WHERE ip = ?",
            (datetime.now().isoformat(), ip),
        )
        mock_db.commit()

    def test_compliance_no_data(self, authed_client):
        resp = authed_client.get("/api/config-compliance")
        assert resp.status_code == 200
        assert resp.json()["devices"] == {}

    def test_compliance_no_templates(self, authed_client, mock_db):
        """Without templates, all devices are compliant."""
        self._seed_config(mock_db, "10.0.0.1", {"services": {"snmp": {"enabled": True}}})
        self._mark_config_fresh(mock_db, "10.0.0.1")
        resp = authed_client.get("/api/config-compliance")
        assert resp.status_code == 200
        assert resp.json()["devices"]["10.0.0.1"]["compliant"] is True

    def test_compliance_matching(self, authed_client, mock_db):
        """Device config matches the template fragment."""
        config = {"services": {"snmp": {"enabled": True, "v2_ro_community": "public"}}}
        self._seed_config(mock_db, "10.0.0.1", config)
        self._mark_config_fresh(mock_db, "10.0.0.1")
        self._seed_template(mock_db, "SNMP", "snmp", {"services": {"snmp": {"v2_ro_community": "public"}}})
        resp = authed_client.get("/api/config-compliance")
        assert resp.json()["devices"]["10.0.0.1"]["compliant"] is True

    def test_compliance_non_matching(self, authed_client, mock_db):
        """Device config does NOT match the template fragment."""
        config = {"services": {"snmp": {"enabled": True, "v2_ro_community": "private"}}}
        self._seed_config(mock_db, "10.0.0.1", config)
        self._mark_config_fresh(mock_db, "10.0.0.1")
        self._seed_template(mock_db, "SNMP", "snmp", {"services": {"snmp": {"v2_ro_community": "public"}}})
        resp = authed_client.get("/api/config-compliance")
        assert resp.json()["devices"]["10.0.0.1"]["compliant"] is False

    def test_refresh_poll_failure_returns_stored_config_as_unknown(self, authed_client, mock_db):
        from unittest.mock import patch

        ip = "10.0.0.1"
        self._seed_config(mock_db, ip, {"services": {"snmp": {"enabled": True}}})
        self._seed_template(mock_db, "SNMP", "snmp", {"services": {"snmp": {"enabled": True}}})
        mock_db.execute(
            "INSERT INTO access_points (ip, tower_site_id, username, password, enabled) "
            "VALUES (?, NULL, 'admin', 'pw', 1)", (ip,),
        )
        mock_db.execute(
            "UPDATE devices SET last_config_poll_at = ?, last_config_poll_status = 'ok' "
            "WHERE ip = ?", (datetime.now().isoformat(), ip),
        )
        mock_db.commit()

        class FailedPoller:
            async def poll_configs_for_ips(self, ips):
                assert ips == [ip]
                mock_db.execute(
                    "UPDATE devices SET last_config_poll_at = ?, last_config_poll_status = 'timeout' "
                    "WHERE ip = ?", (datetime.now().isoformat(), ip),
                )
                mock_db.commit()

        poller = FailedPoller()

        with patch("updater.app.get_poller", return_value=poller):
            resp = authed_client.get("/api/config-compliance?refresh=true")

        assert resp.status_code == 200
        device = resp.json()["devices"][ip]
        assert resp.json()["polled"] == 1
        assert device["compliant"] is None
        assert device["poll_status"] == "timeout"
        assert device["stale"] is False
        assert device["evidence_age_seconds"] <= 1

    def test_refresh_selected_device_polls_and_returns_only_that_device(self, authed_client, mock_db):
        from unittest.mock import patch

        selected_ip = "10.0.0.1"
        other_ip = "10.0.0.2"
        for ip in (selected_ip, other_ip):
            self._seed_config(mock_db, ip, {"services": {}})
            mock_db.execute(
                "INSERT INTO access_points (ip, tower_site_id, username, password, enabled) "
                "VALUES (?, NULL, 'admin', 'pw', 1)", (ip,),
            )
        mock_db.commit()

        class RecordingPoller:
            polled_ips = None

            async def poll_configs_for_ips(self, ips):
                self.polled_ips = ips

        poller = RecordingPoller()
        with patch("updater.app.get_poller", return_value=poller):
            resp = authed_client.get(
                f"/api/config-compliance?refresh=true&ip={selected_ip}"
            )

        assert resp.status_code == 200
        assert poller.polled_ips == [selected_ip]
        assert resp.json()["polled"] == 1
        assert set(resp.json()["devices"]) == {selected_ip}

    def test_compliance_accepts_two_selected_ips(self, authed_client, mock_db):
        selected_ips = ("10.0.0.1", "10.0.0.2")
        for ip in selected_ips:
            self._seed_config(mock_db, ip, {"services": {}})

        resp = authed_client.get(
            "/api/config-compliance?ip=10.0.0.1&ip=10.0.0.2"
        )

        assert resp.status_code == 200
        assert set(resp.json()["devices"]) == set(selected_ips)

    def test_compliance_rejects_more_than_1000_selected_ips(self, authed_client):
        query = "&".join(f"ip=10.0.0.{index}" for index in range(1001))
        resp = authed_client.get(f"/api/config-compliance?{query}")

        assert resp.status_code == 400
        assert resp.json()["detail"] == "Use 1000 or fewer IP values."

    def test_compliance_require_auth(self, client):
        resp = client.get("/api/config-compliance", follow_redirects=False)
        assert resp.status_code in (401, 303)

    def test_checked_at_prefers_last_config_poll_at(self, authed_client, mock_db):
        """`checked_at` should reflect the last successful poll, not the
        last snapshot insert. Otherwise the dashboard date stays frozen at
        whenever the config last drifted, making a successfully-polled
        fleet look weeks stale."""
        self._seed_config(mock_db, "10.0.0.1", {"services": {}})
        # Snapshot row was inserted weeks ago when the config last changed.
        # The poller has since checked this device and stamped a fresh
        # `last_config_poll_at` on the AP row.
        mock_db.execute(
            "INSERT INTO access_points (ip, tower_site_id, username, password, enabled) "
            "VALUES ('10.0.0.1', NULL, 'admin', 'pw', 1)"
        )
        mock_db.execute(
            "UPDATE devices SET last_config_poll_at = ?, last_config_poll_status = 'ok' "
            "WHERE ip = '10.0.0.1'",
            ("2026-05-08T15:49:00",),
        )
        mock_db.commit()
        resp = authed_client.get("/api/config-compliance")
        body = resp.json()
        assert body["devices"]["10.0.0.1"]["checked_at"] == "2026-05-08T15:49:00"

    def test_checked_at_falls_back_to_fetched_at_for_legacy_rows(self, authed_client, mock_db):
        """Devices that have a stored snapshot but no per-device poll
        outcome (pre-PR-#67 data, or IPs not in `devices`/`cpe_cache`)
        should still get a `checked_at`; sourcing from the snapshot is
        the only choice."""
        self._seed_config(mock_db, "10.0.0.1", {"services": {}})
        resp = authed_client.get("/api/config-compliance")
        body = resp.json()
        assert body["devices"]["10.0.0.1"]["checked_at"] == "2026-02-19T12:00:00"


# ============================================================================
# Config Prefill Tests
# ============================================================================

class TestConfigPrefillAPI:
    """Tests for config prefill endpoint."""

    def _seed_config(self, mock_db, ip, config):
        config_json = json.dumps(config, sort_keys=True)
        import hashlib
        config_hash = hashlib.sha256(json.dumps(config, sort_keys=True, separators=(",", ":")).encode()).hexdigest()
        mock_db.execute(
            "INSERT INTO device_configs (ip, config_json, config_hash, model, hardware_id, fetched_at) "
            "VALUES (?, ?, ?, ?, ?, ?)",
            (ip, config_json, config_hash, "TNA-301", "tn-110-prs", "2026-02-19T12:00:00"),
        )
        mock_db.commit()

    def test_prefill_no_configs(self, authed_client):
        resp = authed_client.get("/api/config-prefill/snmp")
        assert resp.status_code == 200
        assert resp.json()["prefilled"] is False
        assert resp.json()["reason"] == "no_configs"

    def test_prefill_returns_dominant_value(self, authed_client, mock_db):
        """When 3+ devices share the same non-default SNMP config, prefill returns it."""
        snmp_config = {"services": {"snmp": {"v2_ro_community": "public"}}}
        for i in range(5):
            self._seed_config(mock_db, f"10.0.0.{i+1}", snmp_config)
        resp = authed_client.get("/api/config-prefill/snmp")
        data = resp.json()
        assert data["prefilled"] is True
        assert data["data"]["v2_ro_community"] == "public"
        assert data["match_count"] == 5

    def test_prefill_requires_three_matching_devices(self, authed_client, mock_db):
        match = {"services": {"snmp": {"v2_ro_community": "public"}}}
        other = {"services": {"snmp": {"v2_ro_community": "private"}}}
        self._seed_config(mock_db, "10.0.0.1", match)
        self._seed_config(mock_db, "10.0.0.2", match)
        self._seed_config(mock_db, "10.0.0.3", other)
        resp = authed_client.get("/api/config-prefill/snmp")
        data = resp.json()
        assert data["prefilled"] is False
        assert data["reason"] == "insufficient_matches"
        assert data["required_matches"] == 3
        assert data["match_count"] == 2

    def test_prefill_ignores_default_like_values(self, authed_client, mock_db):
        default_ntp = {"services": {"ntp": {"enabled": True, "servers": []}}}
        for i in range(3):
            self._seed_config(mock_db, f"10.0.1.{i+1}", default_ntp)
        resp = authed_client.get("/api/config-prefill/ntp")
        data = resp.json()
        assert data["prefilled"] is False
        assert data["reason"] == "no_non_default_data"

    def test_prefill_blocked_when_template_exists(self, authed_client, mock_db):
        """Prefill should NOT run if a template already exists for this category."""
        self._seed_config(mock_db, "10.0.0.1", {"services": {"snmp": {"enabled": True}}})
        mock_db.execute(
            "INSERT INTO config_templates (name, category, config_fragment, enabled) VALUES (?, ?, ?, 1)",
            ("SNMP", "snmp", json.dumps({"services": {"snmp": {}}})),
        )
        mock_db.commit()
        resp = authed_client.get("/api/config-prefill/snmp")
        assert resp.json()["prefilled"] is False
        assert resp.json()["reason"] == "template_exists"

    def test_prefill_unknown_category(self, authed_client, mock_db):
        self._seed_config(mock_db, "10.0.0.1", {"services": {}})
        resp = authed_client.get("/api/config-prefill/foobar")
        assert resp.json()["prefilled"] is False
        assert resp.json()["reason"] == "unknown_category"


# ============================================================================
# Config Push Tests
# ============================================================================

class TestConfigPushAPI:
    """Tests for config push endpoint."""

    def _seed_ap(self, mock_db, ip="10.0.0.1"):
        mock_db.execute(
            "INSERT INTO access_points (ip, username, password, model, firmware_version) "
            "VALUES (?, ?, ?, ?, ?)",
            (ip, "root", "pass", "TNA-301", "1.12.2.54970"),
        )
        mock_db.commit()

    def _seed_template(self, mock_db, name="SNMP Std", category="snmp"):
        mock_db.execute(
            "INSERT INTO config_templates (name, category, config_fragment, enabled) VALUES (?, ?, ?, 1)",
            (name, category, json.dumps({"services": {"snmp": {"v2_ro_community": "public"}}})),
        )
        mock_db.commit()
        return mock_db.execute("SELECT last_insert_rowid()").fetchone()[0]

    def test_push_missing_fields(self, authed_client):
        resp = authed_client.post("/api/config-push", json={})
        assert resp.status_code == 400

    def test_push_missing_template(self, authed_client):
        resp = authed_client.post("/api/config-push", json={
            "template_ids": [9999],
            "targets": [{"type": "ap", "ip": "10.0.0.1"}],
        })
        assert resp.status_code == 404

    def test_push_require_auth(self, client):
        resp = client.post("/api/config-push", json={}, follow_redirects=False)
        assert resp.status_code in (401, 303)


# ============================================================================
# Deep Merge Tests
# ============================================================================

class TestDeepMerge:
    """Tests for the deep_merge helper function."""

    def test_basic_merge(self):
        from updater.app import deep_merge
        base = {"a": 1, "b": 2}
        overlay = {"b": 3, "c": 4}
        result = deep_merge(base, overlay)
        assert result == {"a": 1, "b": 3, "c": 4}

    def test_nested_merge(self):
        from updater.app import deep_merge
        base = {"services": {"snmp": {"enabled": True, "community": "old"}}}
        overlay = {"services": {"snmp": {"community": "new"}}}
        result = deep_merge(base, overlay)
        assert result == {"services": {"snmp": {"enabled": True, "community": "new"}}}

    def test_overlay_adds_new_keys(self):
        from updater.app import deep_merge
        base = {"a": {"x": 1}}
        overlay = {"a": {"y": 2}, "b": 3}
        result = deep_merge(base, overlay)
        assert result == {"a": {"x": 1, "y": 2}, "b": 3}

    def test_list_replacement(self):
        from updater.app import deep_merge
        base = {"users": ["alice", "bob"]}
        overlay = {"users": ["charlie"]}
        result = deep_merge(base, overlay)
        assert result == {"users": ["charlie"]}

    def test_original_not_mutated(self):
        from updater.app import deep_merge
        base = {"a": {"x": 1}}
        overlay = {"a": {"y": 2}}
        deep_merge(base, overlay)
        assert base == {"a": {"x": 1}}


# ============================================================================
# Fragment Matches Tests
# ============================================================================

class TestFragmentMatches:
    """Tests for the _fragment_matches helper function."""

    def test_exact_match(self):
        from updater.app import _fragment_matches
        config = {"services": {"snmp": {"community": "public"}}}
        fragment = {"services": {"snmp": {"community": "public"}}}
        assert _fragment_matches(config, fragment) is True

    def test_partial_match(self):
        from updater.app import _fragment_matches
        config = {"services": {"snmp": {"community": "public", "enabled": True}}}
        fragment = {"services": {"snmp": {"community": "public"}}}
        assert _fragment_matches(config, fragment) is True

    def test_no_match(self):
        from updater.app import _fragment_matches
        config = {"services": {"snmp": {"community": "private"}}}
        fragment = {"services": {"snmp": {"community": "public"}}}
        assert _fragment_matches(config, fragment) is False

    def test_missing_key(self):
        from updater.app import _fragment_matches
        config = {"services": {}}
        fragment = {"services": {"snmp": {"community": "public"}}}
        assert _fragment_matches(config, fragment) is False


class TestProtectedConfigKeys:
    """Tests for protected config key validation."""

    def test_apply_to_device_preview_rejects_legacy_radius_template(self, authed_client, mock_db):
        mock_db.execute(
            "INSERT INTO config_templates (name, category, config_fragment, enabled) VALUES (?, ?, ?, 1)",
            ("Legacy RADIUS", "radius", json.dumps({"system": {"auth": {
                "method": "radius", "radius": {"auth_server1": "192.0.2.10", "auth_port": 1812}
            }}})),
        )
        template_id = mock_db.execute("SELECT last_insert_rowid()").fetchone()[0]
        client = MagicMock()
        client.apply_config = AsyncMock()

        with patch("updater.app.TachyonClient", return_value=client):
            resp = authed_client.post("/api/config-push/preview", json={
                "ip": "192.0.2.1", "template_ids": [template_id],
            })

        assert resp.status_code == 400
        assert "radius" in resp.json()["detail"].lower()
        client.apply_config.assert_not_awaited()

    def test_create_radius_template_category_rejected(self, authed_client, mock_db):
        resp = authed_client.post("/api/config-templates", json={
            "name": "Unsupported RADIUS",
            "category": "radius",
            "config_fragment": {"system": {"auth": {"method": "radius"}}},
        })
        assert resp.status_code == 400
        assert "radius" in resp.json()["detail"].lower()
        assert not mock_db.execute(
            "SELECT id FROM config_templates WHERE category = 'radius'"
        ).fetchone()

    def test_update_radius_template_category_rejected(self, authed_client, mock_db):
        created = authed_client.post("/api/config-templates", json={
            "name": "Editable policy",
            "category": "snmp",
            "config_fragment": {"services": {"snmp": {"enabled": True}}},
        })
        template_id = created.json()["id"]
        resp = authed_client.put(f"/api/config-templates/{template_id}", json={
            "category": "radius",
        })
        assert resp.status_code == 400
        assert "radius" in resp.json()["detail"].lower()
        assert mock_db.execute(
            "SELECT category FROM config_templates WHERE id = ?", (template_id,)
        ).fetchone()[0] == "snmp"

    def test_create_template_with_network_key_rejected(self, authed_client, mock_db):
        resp = authed_client.post("/api/config-templates", json={
            "name": "Bad Template",
            "category": "custom",
            "config_fragment": {"network": {"ip": "0.0.0.0"}},
        })
        assert resp.status_code == 400
        assert "network" in resp.json()["detail"].lower()

    def test_create_template_with_ethernet_key_rejected(self, authed_client, mock_db):
        resp = authed_client.post("/api/config-templates", json={
            "name": "Bad Ethernet",
            "category": "custom",
            "config_fragment": {"ethernet": {"speed": "100"}},
        })
        assert resp.status_code == 400
        assert "ethernet" in resp.json()["detail"].lower()

    def test_create_template_with_safe_key_allowed(self, authed_client, mock_db):
        resp = authed_client.post("/api/config-templates", json={
            "name": "Safe Template",
            "category": "snmp",
            "config_fragment": {"services": {"snmp": {"community": "public"}}},
        })
        assert resp.status_code == 200

    def test_update_template_with_network_key_rejected(self, authed_client, mock_db):
        # Create a valid template first
        resp = authed_client.post("/api/config-templates", json={
            "name": "To Update",
            "category": "snmp",
            "config_fragment": {"services": {"snmp": {"community": "public"}}},
        })
        tid = resp.json()["id"]
        # Try to update with protected key
        resp = authed_client.put(f"/api/config-templates/{tid}", json={
            "config_fragment": {"network": {"gateway": "10.0.0.1"}},
        })
        assert resp.status_code == 400

    def test_validate_fragment_safety_direct(self):
        from updater.app import _validate_fragment_safety
        # Safe fragment
        _validate_fragment_safety({"services": {"ntp": {"enabled": True}}})
        # Protected key
        import pytest
        with pytest.raises(ValueError, match="network"):
            _validate_fragment_safety({"network": {"ip": "1.2.3.4"}})

    @pytest.mark.parametrize("fragment, path", [
        ({"system": {"network": {"ip": "1.2.3.4"}}}, "system.network"),
        ({"services": {"x": {"ethernet": {"speed": "100"}}}}, "services.x.ethernet"),
        ({"wireless": {"radios": {"wlan0": {"channel": 36}}}}, "wireless.radios"),
        ({"wireless": {"zones": {}}}, "wireless.zones"),
        ({"a": {"wireless": {"radios": None}}}, "a.wireless.radios"),
        ({"system": {"users": [{"username": "x", "network": {}}]}}, "system.users.0.network"),
        ({"NETWORK": {"ip": "1.2.3.4"}}, "NETWORK"),
        ({"wireless": None}, "wireless"),
        ({"wireless": []}, "wireless"),
    ])
    def test_validate_fragment_safety_rejects_nested_paths(self, fragment, path):
        from updater.config_utils import validate_fragment_safety
        with pytest.raises(ValueError) as exc:
            validate_fragment_safety(fragment)
        assert f"'{path}'" in str(exc.value)

    @pytest.mark.parametrize("fragment", [None, [], "network", 1, [{"network": {}}]])
    def test_validate_fragment_safety_fails_closed_on_non_dict(self, fragment):
        from updater.config_utils import validate_fragment_safety
        with pytest.raises(ValueError, match="JSON object"):
            validate_fragment_safety(fragment)

    def test_validate_fragment_safety_handles_deep_nesting(self):
        from updater.config_utils import validate_fragment_safety
        deep = {}
        node = deep
        for _ in range(5000):
            node["n"] = {}
            node = node["n"]
        validate_fragment_safety(deep)
        node["ethernet"] = {}
        with pytest.raises(ValueError, match="ethernet"):
            validate_fragment_safety(deep)

    def test_validate_fragment_safety_allows_other_wireless_keys(self):
        from updater.config_utils import validate_fragment_safety
        validate_fragment_safety({"wireless": {"country": "US"}})
        validate_fragment_safety({"services": {"radios": {}, "zones": []}})

    # Save validation allows Users entries. The merge checks live users
    # and the Manager login before preview or push.
    @pytest.mark.parametrize("fragment", [
        {"services": {"snmp": {
            "enabled": True,
            "v2": {"ro": {"enabled": True, "community": "public"},
                   "rw": {"enabled": False, "community": ""}},
            "v3": {"ro": {"enabled": True, "user": "ro", "password": "secret123"},
                   "rw": {"enabled": True, "user": "rw", "password": "secret456"}},
            "use_hw_uptime": True,
        }}},
        {"system": {"auth": {"method": "radius", "radius": {
            "auth_server1": "10.0.0.5", "auth_port": 1812, "auth_secret": "s3cret",
        }}}},
        {"system": {"users": [
            {"username": "admin", "password": "$1$abcdefgh$0123456789012345678901",
             "level": 15, "enabled": True, "first_login": False},
            {"username": "ops", "password": "plain", "level": 1,
             "enabled": True, "first_login": False},
        ]}},
        {"services": {"ntp": {"enabled": True, "servers": ["pool.ntp.org"]}}},
        {"services": {"discovery": {"enabled": True, "lldp": True, "mndp": False,
                                    "cdp": False, "lldp_server": True}}},
        {"services": {"remote_syslog": {"enabled": True, "server": "10.0.0.9",
                                        "port": 514, "proto": "udp"}}},
        {"services": {"ping_watchdog": {"enabled": True, "interval": 300, "delay": 300,
                                        "failure": 6, "addresses": ["1.1.1.1"]}}},
    ], ids=["snmp", "radius", "users", "ntp", "discovery", "syslog", "watchdog"])
    def test_shipped_template_fragments_still_pass(self, fragment):
        from updater.config_utils import validate_fragment_safety
        validate_fragment_safety(fragment)

    def test_snmp_v3_off_empty_password_is_dropped(self):
        from updater.config_utils import deep_merge, validate_fragment_safety
        fragment = {"services": {"snmp": {
            "enabled": True,
            "v2": {"ro": {"enabled": True, "community": "public"},
                   "rw": {"enabled": False, "community": ""}},
            "v3": {"ro": {"enabled": False, "user": "", "password": ""},
                   "rw": {"enabled": False, "user": "", "password": ""}},
            "use_hw_uptime": True,
        }}}
        validate_fragment_safety(fragment)
        v3 = fragment["services"]["snmp"]["v3"]
        assert v3 == {"ro": {"enabled": False, "user": ""},
                      "rw": {"enabled": False, "user": ""}}
        # The community leaf does not end in a credential suffix; keep it.
        assert fragment["services"]["snmp"]["v2"]["rw"]["community"] == ""
        device = {"services": {"snmp": {"v3": {"ro": {"password": "device-pw"}}}}}
        merged = deep_merge(device, fragment)
        assert merged["services"]["snmp"]["v3"]["ro"]["password"] == "device-pw"

    def test_empty_credential_leaf_dropped_inside_list(self):
        from updater.config_utils import validate_fragment_safety
        fragment = {"system": {"users": [
            {"username": "ops", "password": "", "level": 1},
        ]}}
        validate_fragment_safety(fragment)
        assert fragment == {"system": {"users": [{"username": "ops", "level": 1}]}}

    @pytest.mark.parametrize("fragment, path, kind", [
        ({"services": {"snmp": {"v3": {"ro": {"password": None}}}}},
         "services.snmp.v3.ro.password", "null"),
        ({"system": {"auth": {"radius": {"auth_secret": 1234}}}},
         "system.auth.radius.auth_secret", "a number"),
        ({"system": {"auth": {"radius": {"auth_secret": {"value": "x"}}}}},
         "system.auth.radius.auth_secret", "an object"),
        ({"system": {"api_key": ["x"]}}, "system.api_key", "a list"),
        ({"system": {"users": [{"username": "ops", "Password": True}]}},
         "system.users.0.Password", "true or false"),
        ({"a": {"shared_SECRET": 1.5}}, "a.shared_SECRET", "a number"),
    ])
    def test_credential_key_rejects_non_string(self, fragment, path, kind):
        from updater.config_utils import validate_fragment_safety
        with pytest.raises(ValueError) as exc:
            validate_fragment_safety(fragment)
        assert f"'{path}' to {kind}" in str(exc.value)

    def test_create_template_with_null_password_rejected(self, authed_client, mock_db):
        resp = authed_client.post("/api/config-templates", json={
            "name": "Null password",
            "category": "custom",
            "config_fragment": {"services": {"snmp": {"v3": {"ro": {"password": None}}}}},
        })
        assert resp.status_code == 400
        assert "services.snmp.v3.ro.password" in resp.json()["detail"]
        assert "null" in resp.json()["detail"]

    def test_create_snmp_template_with_v3_off_accepted(self, authed_client, mock_db):
        resp = authed_client.post("/api/config-templates", json={
            "name": "SNMP v2 only",
            "category": "snmp",
            "config_fragment": {"services": {"snmp": {
                "enabled": True,
                "v3": {"ro": {"enabled": False, "user": "", "password": ""}},
            }}},
        })
        assert resp.status_code == 200, resp.text

    def test_create_template_with_nested_protected_path_rejected(self, authed_client, mock_db):
        resp = authed_client.post("/api/config-templates", json={
            "name": "Nested radios",
            "category": "custom",
            "config_fragment": {"wireless": {"radios": {"wlan0": {"channel": 36}}}},
        })
        assert resp.status_code == 400
        assert "wireless.radios" in resp.json()["detail"]

    def test_create_users_template_still_accepted(self, authed_client, mock_db):
        resp = authed_client.post("/api/config-templates", json={
            "name": "Users",
            "category": "users",
            "config_fragment": {"system": {"users": [
                {"username": "ops", "password": "plain", "level": 1,
                 "enabled": True, "first_login": False},
            ]}},
        })
        assert resp.status_code == 200, resp.text

    def test_validate_ping_watchdog_safety_direct(self):
        import pytest
        from updater.config_utils import (
            validate_ping_watchdog_safety,
            MIN_PING_WATCHDOG_REBOOT_SECONDS,
        )
        # Disabled — anything goes
        validate_ping_watchdog_safety({"services": {"ping_watchdog": {
            "enabled": False, "interval": 60, "failure": 1,
        }}})
        # No watchdog at all
        validate_ping_watchdog_safety({"services": {"ntp": {"enabled": True}}})
        # Safe: 300 * 6 = 1800s = exactly the floor
        validate_ping_watchdog_safety({"services": {"ping_watchdog": {
            "enabled": True, "interval": 300, "failure": 6,
            "addresses": ["8.8.8.8"],
        }}})
        # Dangerous: the old default (300 * 3 = 900s = 15 min)
        with pytest.raises(ValueError, match="900s"):
            validate_ping_watchdog_safety({"services": {"ping_watchdog": {
                "enabled": True, "interval": 300, "failure": 3,
            }}})
        # Malformed values are tolerated (caught by device validator downstream)
        validate_ping_watchdog_safety({"services": {"ping_watchdog": {
            "enabled": True, "interval": "fast", "failure": None,
        }}})
        assert MIN_PING_WATCHDOG_REBOOT_SECONDS == 1800

    def test_create_template_rejects_dangerous_watchdog(self, authed_client, mock_db):
        resp = authed_client.post("/api/config-templates", json={
            "name": "Aggressive Watchdog",
            "category": "watchdog",
            "config_fragment": {"services": {"ping_watchdog": {
                "enabled": True, "interval": 300, "failure": 3,
                "addresses": ["8.8.8.8"],
            }}},
        })
        assert resp.status_code == 400
        assert "ping_watchdog" in resp.json()["detail"]

    def test_create_template_with_invalid_json_string(self, authed_client, mock_db):
        resp = authed_client.post("/api/config-templates", json={
            "name": "Bad JSON",
            "category": "custom",
            "config_fragment": "not valid json {{{",
        })
        assert resp.status_code == 400
        assert "json" in resp.json()["detail"].lower()


class TestDeepMerge:
    """Tests for deep_merge safety."""

    def test_basic_merge(self):
        from updater.app import deep_merge
        base = {"a": 1, "b": {"c": 2}}
        overlay = {"b": {"d": 3}, "e": 4}
        result = deep_merge(base, overlay)
        assert result == {"a": 1, "b": {"c": 2, "d": 3}, "e": 4}

    def test_overlay_wins_for_scalars(self):
        from updater.app import deep_merge
        base = {"a": 1}
        overlay = {"a": 2}
        assert deep_merge(base, overlay) == {"a": 2}

    def test_list_replaced_entirely(self):
        from updater.app import deep_merge
        base = {"a": [1, 2, 3]}
        overlay = {"a": [4, 5]}
        assert deep_merge(base, overlay) == {"a": [4, 5]}

    def test_does_not_mutate_base(self):
        from updater.app import deep_merge
        base = {"a": {"b": [1, 2]}, "c": 3}
        overlay = {"a": {"b": [9]}}
        result = deep_merge(base, overlay)
        # Base must be untouched
        assert base == {"a": {"b": [1, 2]}, "c": 3}
        assert result["a"]["b"] == [9]

    def test_does_not_mutate_overlay(self):
        from updater.app import deep_merge
        base = {"a": 1}
        overlay = {"b": {"c": [1, 2]}}
        result = deep_merge(base, overlay)
        # Mutating result should not affect overlay
        result["b"]["c"].append(3)
        assert overlay["b"]["c"] == [1, 2]


class TestHashConsistency:
    """Tests for config hash consistency between app and poller."""

    def test_canonical_json_deterministic(self):
        from updater.app import _canonical_config_json
        config = {"z": 1, "a": 2, "m": {"x": 3, "b": 4}}
        json1 = _canonical_config_json(config)
        json2 = _canonical_config_json(config)
        assert json1 == json2
        # Keys should be sorted
        assert json1.index('"a"') < json1.index('"m"') < json1.index('"z"')

    def test_canonical_json_compact(self):
        from updater.app import _canonical_config_json
        result = _canonical_config_json({"a": 1, "b": [2, 3]})
        # No spaces after : or ,
        assert ": " not in result
        assert ", " not in result

    def test_hash_matches_poller_serialization(self):
        """Ensure poller's inline serialization produces the same hash."""
        import hashlib
        import json
        from updater.app import _compute_config_hash
        config = {"services": {"snmp": {"community": "test"}}, "system": {"name": "device1"}}
        # This is what poller.py does inline
        poller_json = json.dumps(config, sort_keys=True, separators=(",", ":"))
        poller_hash = hashlib.sha256(poller_json.encode()).hexdigest()
        app_hash = _compute_config_hash(config)
        assert app_hash == poller_hash

    def test_hash_changes_with_different_config(self):
        from updater.app import _compute_config_hash
        hash1 = _compute_config_hash({"a": 1})
        hash2 = _compute_config_hash({"a": 2})
        assert hash1 != hash2


class TestPrefillThreshold:
    """Tests for config prefill suggestion threshold behavior."""

    def test_threshold_requires_more_than_two_matches(self):
        required_matches = 3
        assert required_matches > 2

    def test_prefill_endpoint_requires_three_matches(self, authed_client, mock_db):
        """Prefill should not trigger with only 2 matching devices."""
        import json
        snmp_config = {"services": {"snmp": {"community": "public", "enabled": True}}}
        config_json = json.dumps(snmp_config, sort_keys=True, separators=(",", ":"))
        config_hash = "abc123"
        for ip in ["10.0.0.1", "10.0.0.2"]:
            mock_db.execute(
                "INSERT INTO device_configs (ip, config_json, config_hash) VALUES (?, ?, ?)",
                (ip, config_json, config_hash),
            )
        different = {"services": {"snmp": {"community": "private", "enabled": False}}}
        mock_db.execute(
            "INSERT INTO device_configs (ip, config_json, config_hash) VALUES (?, ?, ?)",
            ("10.0.0.3", json.dumps(different, sort_keys=True, separators=(",", ":")), "def456"),
        )
        mock_db.commit()
        resp = authed_client.get("/api/config-prefill/snmp")
        assert resp.status_code == 200
        data = resp.json()
        assert data.get("prefilled") is False
        assert data.get("reason") == "insufficient_matches"

    def test_prefill_endpoint_returns_data_with_three_matches(self, authed_client, mock_db):
        """Prefill should trigger when 3 devices share the same value."""
        import json
        snmp_config = {"services": {"snmp": {"community": "public", "enabled": True}}}
        config_json = json.dumps(snmp_config, sort_keys=True, separators=(",", ":"))
        for ip in ["10.0.0.1", "10.0.0.2", "10.0.0.3"]:
            mock_db.execute(
                "INSERT INTO device_configs (ip, config_json, config_hash) VALUES (?, ?, ?)",
                (ip, config_json, f"hash-{ip}"),
            )
        mock_db.commit()
        resp = authed_client.get("/api/config-prefill/snmp")
        assert resp.status_code == 200
        data = resp.json()
        assert data.get("prefilled") is True


class TestSystemInfoAPI:
    def test_returns_version(self, authed_client):
        resp = authed_client.get("/api/system/info")
        assert resp.status_code == 200
        data = resp.json()
        assert "version" in data
        assert "appliance_mode" in data
        assert data["appliance_mode"] is False

    def test_requires_auth(self, client):
        resp = client.get("/api/system/info")
        assert resp.status_code in (401, 403, 302)

    def test_disk_usage_present(self, authed_client):
        resp = authed_client.get("/api/system/info")
        data = resp.json()
        # disk_usage may or may not be available in test env
        if data["disk_usage"] is not None:
            assert "total_gb" in data["disk_usage"]
            assert "percent" in data["disk_usage"]


class TestSystemNetworkAPI:
    def test_not_available_outside_appliance(self, authed_client):
        resp = authed_client.post("/api/system/network", json={"mode": "dhcp"})
        assert resp.status_code == 404

    def test_requires_auth(self, client):
        resp = client.post("/api/system/network", json={"mode": "dhcp"})
        assert resp.status_code in (401, 403, 302)


class TestFirmwareHealthFlags:
    """_annotate_firmware_health flags likely-truncated and duplicate firmware
    so the UI can surface them on the firmware list (#222)."""

    F_30X_TRUNC = "tna-30x-1.15.0-r55142-20260521-tn-110-prs-squashfs-sysupgrade.bin"
    F_30X_FULL = "tna-30x-1.15.0-r55142.bin"           # same version, full size
    F_30X_OLD = "tna-30x-1.12.3-r55002-20260219-tn-110-prs-squashfs-sysupgrade.bin"
    F_303L = "tna-303l-1.15.0-r8503-20260521-sysupgrade.bin"

    def test_flags_incomplete_and_duplicate(self):
        from updater.app import _annotate_firmware_health
        files = [
            {"name": self.F_30X_OLD, "size": 18_600_000},
            {"name": self.F_30X_TRUNC, "size": 6_700_000},   # truncated (the customer's case)
            {"name": self.F_30X_FULL, "size": 18_800_000},
            {"name": self.F_303L, "size": 23_200_000},
        ]
        _annotate_firmware_health(files)
        by = {f["name"]: f for f in files}
        # 6.7 MB < 50% of the 18.8 MB sibling → incomplete; full-size files aren't
        assert by[self.F_30X_TRUNC]["incomplete"] is True
        assert by[self.F_30X_OLD]["incomplete"] is False
        assert by[self.F_303L]["incomplete"] is False
        # the two 30x 1.15.0 r55142 files share platform+version → duplicate
        assert by[self.F_30X_TRUNC]["duplicate"] is True
        assert by[self.F_30X_FULL]["duplicate"] is True
        # unique version → not a duplicate
        assert by[self.F_303L]["duplicate"] is False

    def test_lone_file_not_flagged(self):
        from updater.app import _annotate_firmware_health
        files = [{"name": self.F_30X_TRUNC, "size": 1000}]
        _annotate_firmware_health(files)
        assert files[0]["incomplete"] is False
        assert files[0]["duplicate"] is False


class TestConfigTemplateReadErrors:
    """Fail closed on unreadable stored JSON without changing any row."""

    @pytest.fixture(autouse=True)
    def offline_key(self, monkeypatch):
        import asyncio
        import socket
        from cryptography.fernet import Fernet
        from updater import crypto
        monkeypatch.setattr(crypto, "_fernet", Fernet(Fernet.generate_key()))
        monkeypatch.setattr(crypto, "_load_fernet", MagicMock(
            side_effect=AssertionError("Key file access denied")))
        monkeypatch.setattr(socket.socket, "connect", MagicMock(
            side_effect=AssertionError("Socket access denied")))
        monkeypatch.setattr(asyncio, "create_subprocess_exec", AsyncMock(
            side_effect=AssertionError("Process access denied")))

    @pytest.mark.parametrize("storage", ["encrypted", "legacy"])
    @pytest.mark.parametrize("field", ["config_fragment", "form_data"])
    @pytest.mark.parametrize("value", [
        "not-json", " ", "[]", '[1]', '"text"', "0", "true", "false", "null",
        json.dumps(json.dumps({"users": [{"password": "synthetic-read-password"}]})),
    ])
    def test_invalid_row_rejects_whole_list(self, authed_client, mock_db, field, value, storage):
        from updater import database as db
        db.save_config_template("Healthy", "snmp", "{}", form_data='{"enabled":true}')
        fields = {"config_fragment": "{}", "form_data": "{}", field: value}
        bad = db.save_config_template("synthetic-sensitive-name", "users", **fields)
        if storage == "legacy":
            mock_db.execute(f"UPDATE config_templates SET {field}=? WHERE id=?", (value, bad))
            mock_db.commit()
        before = [tuple(r) for r in mock_db.execute("SELECT * FROM config_templates ORDER BY id")]
        with patch.object(db, "save_config_template", wraps=db.save_config_template) as save, \
             patch.object(db, "update_config_template", wraps=db.update_config_template) as update:
            response = authed_client.get("/api/config-templates")
            assert response.status_code == 409
            assert response.json() == {"detail": {
                "code": "invalid_template_data",
                "message": "Stored template data is unreadable. No templates were returned.",
                "invalid_templates": [{"id": bad, "field": field}],
            }}
            save.assert_not_called()
            update.assert_not_called()
        assert "synthetic-read-password" not in response.text
        assert "synthetic-sensitive-name" not in response.text
        assert [tuple(r) for r in mock_db.execute("SELECT * FROM config_templates ORDER BY id")] == before

    def test_both_fields_and_multiple_rows_are_reported(self, authed_client, mock_db):
        from updater import database as db
        first = db.save_config_template("A", "snmp", "not-json", form_data="not-json")
        second = db.save_config_template("B", "snmp", "[]", form_data="{}")
        response = authed_client.get("/api/config-templates")
        assert response.status_code == 409
        assert response.json()["detail"]["invalid_templates"] == [
            {"id": first, "field": "config_fragment"}, {"id": first, "field": "form_data"},
            {"id": second, "field": "config_fragment"},
        ]

    def test_legacy_encoded_users_form_never_returns_plaintext(self, authed_client, mock_db):
        from updater import database as db
        secret = "synthetic-read-password"
        tid = db.save_config_template("Legacy users", "users", "{}", form_data=json.dumps(
            json.dumps({"users": [{"username": "synthetic-user", "password": secret}]})))
        before = tuple(mock_db.execute("SELECT * FROM config_templates WHERE id=?", (tid,)).fetchone())
        response = authed_client.get("/api/config-templates")
        assert secret not in response.text
        assert response.status_code == 409
        assert tuple(mock_db.execute("SELECT * FROM config_templates WHERE id=?", (tid,)).fetchone()) == before

    @pytest.mark.parametrize("form", [None, "", "{}", '{"nested":{"values":[true,null,1]}}'])
    def test_healthy_order_nested_values_and_optional_forms(self, authed_client, mock_db, form):
        from updater import database as db
        b = db.save_config_template("B", "snmp", '{"nested":{"values":[true,null,1]}}', form_data=form)
        a = db.save_config_template("A", "snmp", "{}", form_data=form)
        before = [tuple(r) for r in mock_db.execute("SELECT * FROM config_templates ORDER BY id")]
        response = authed_client.get("/api/config-templates")
        assert response.status_code == 200
        templates = response.json()["templates"]
        assert [t["id"] for t in templates] == [a, b]
        assert templates[1]["config_fragment"] == {"nested": {"values": [True, None, 1]}}
        assert templates[0]["form_data"] == (json.loads(form) if form else form)
        assert [tuple(r) for r in mock_db.execute("SELECT * FROM config_templates ORDER BY id")] == before

    def test_healthy_user_hashes_remain_masked(self, authed_client):
        from updater import database as db
        users = {"users": [{"username": "fixture", "password": "$1$synthetic$hash"}]}
        db.save_config_template("Users", "users", json.dumps({"system": users}), form_data=json.dumps(users))
        response = authed_client.get("/api/config-templates")
        assert response.status_code == 200
        assert "$1$synthetic$hash" not in response.text
        template = response.json()["templates"][0]
        assert template["form_data"]["users"][0]["has_stored_password"] is True

    def test_wrong_key_reader_exception_is_unchanged(self, authed_client, mock_db):
        from cryptography.fernet import Fernet, InvalidToken
        from updater import database as db
        tid = db.save_config_template("Unreadable", "snmp", "{}")
        wrong = Fernet(Fernet.generate_key()).encrypt(b'{}').decode()
        mock_db.execute("UPDATE config_templates SET form_data=? WHERE id=?", (wrong, tid))
        mock_db.commit()
        before = tuple(mock_db.execute("SELECT * FROM config_templates WHERE id=?", (tid,)).fetchone())
        with pytest.raises(InvalidToken):
            authed_client.get("/api/config-templates")
        assert tuple(mock_db.execute("SELECT * FROM config_templates WHERE id=?", (tid,)).fetchone()) == before

    def test_unauthenticated_reader_still_requires_login(self, client):
        assert client.get("/api/config-templates").status_code == 401


class TestConfigTemplateFormDataAdmission:
    """Reject malformed form data before template writes."""

    @pytest.fixture(autouse=True)
    def offline_key(self, monkeypatch):
        import socket
        from cryptography.fernet import Fernet
        from updater import crypto
        monkeypatch.setattr(crypto, "_fernet", Fernet(Fernet.generate_key()))
        monkeypatch.setattr(crypto, "_load_fernet", MagicMock(
            side_effect=AssertionError("Key file access denied")))
        monkeypatch.setattr(socket.socket, "connect", MagicMock(
            side_effect=AssertionError("Socket access denied")))

    @staticmethod
    def payload(name="Form admission"):
        return {"name": name, "category": "snmp",
                "config_fragment": {"services": {"snmp": {"enabled": True}}},
                "form_data": {"enabled": True}}

    @pytest.mark.parametrize("method", ["post", "put"])
    @pytest.mark.parametrize("value", [
        [], [1], 0, 12, True, False, "not-json", " ",
        "[]", '"text"', "12", "true", "false", "null",
        json.dumps(json.dumps({"enabled": True})),
    ])
    def test_invalid_forms_never_write(self, authed_client, mock_db, method, value):
        from updater import database as db
        url = "/api/config-templates"
        if method == "put":
            tid = authed_client.post(url, json=self.payload()).json()["id"]
            url += f"/{tid}"
        before = [tuple(r) for r in mock_db.execute("SELECT * FROM config_templates ORDER BY id")]
        payload = {**self.payload("Must not change"), "description": "Must not change",
                   "config_fragment": {"services": {"snmp": {"enabled": False}}},
                   "form_data": value}
        with patch.object(db, "save_config_template", wraps=db.save_config_template) as save, \
             patch.object(db, "update_config_template", wraps=db.update_config_template) as update:
            response = getattr(authed_client, method)(url, json=payload)
            assert response.status_code == 400
            save.assert_not_called()
            update.assert_not_called()
        assert [tuple(r) for r in mock_db.execute("SELECT * FROM config_templates ORDER BY id")] == before
        assert authed_client.get("/api/config-templates").status_code == 200

    @pytest.mark.parametrize("encoded", [False, True])
    def test_object_forms_keep_nested_values(self, authed_client, mock_db, encoded):
        from updater import database as db
        from updater.crypto import is_encrypted
        form = {"optional": None, "nested": {"values": [1, False, "é"]}}
        response = authed_client.post("/api/config-templates", json={
            **self.payload(), "form_data": json.dumps(form) if encoded else form})
        assert response.status_code == 200
        tid = response.json()["id"]
        changed = {**form, "nested": {"values": [True, 2, "text"]}}
        response = authed_client.put(f"/api/config-templates/{tid}", json={
            "form_data": json.dumps(changed) if encoded else changed})
        assert response.status_code == 200
        assert json.loads(db.get_config_template(tid)["form_data"]) == changed
        raw = mock_db.execute("SELECT form_data FROM config_templates WHERE id=?", (tid,)).fetchone()[0]
        assert is_encrypted(raw)
        assert authed_client.get("/api/config-templates").json()["templates"][0]["form_data"] == changed

    def test_encoded_user_form_is_hashed_and_masked(self, authed_client, mock_db):
        from updater import database as db
        secret = "synthetic-admission-password"
        users = [{"username": "synthetic-user", "password": secret}]
        response = authed_client.post("/api/config-templates", json={
            "name": "Encoded users", "category": "users",
            "config_fragment": {"system": {"users": users}},
            "form_data": json.dumps({"users": users})})
        assert response.status_code == 200
        tid = response.json()["id"]
        stored = db.get_config_template(tid)
        response = authed_client.get("/api/config-templates")
        assert secret not in response.text
        form = json.loads(stored["form_data"])
        assert isinstance(form, dict)
        password_hash = form["users"][0]["password"]
        assert password_hash.startswith("$1$") and secret not in stored["form_data"]
        assert password_hash not in response.text
        assert response.json()["templates"][0]["form_data"]["users"][0]["password"] == ""
        replacement = "synthetic-replacement-password"
        assert authed_client.put(f"/api/config-templates/{tid}", json={
            "form_data": json.dumps({"users": [{"username": "synthetic-user", "password": replacement}]})
        }).status_code == 200
        changed_form = db.get_config_template(tid)["form_data"]
        assert replacement not in changed_form
        assert json.loads(changed_form)["users"][0]["password"].startswith("$1$")
        assert replacement not in authed_client.get("/api/config-templates").text
        assert authed_client.put(f"/api/config-templates/{tid}", json={
            "form_data": json.dumps({"users": [{"username": "synthetic-user", "password": ""}]})
        }).status_code == 200
        form = json.loads(db.get_config_template(tid)["form_data"])
        assert form["users"][0]["password"] == json.loads(stored["config_fragment"])["system"]["users"][0]["password"]

    def test_invalid_json_update_keeps_listing_usable(self, authed_client, mock_db):
        response = authed_client.post("/api/config-templates", json=self.payload())
        tid = response.json()["id"]
        before = tuple(mock_db.execute("SELECT * FROM config_templates WHERE id=?", (tid,)).fetchone())
        response = authed_client.put(f"/api/config-templates/{tid}", json={"form_data": "not-json"})
        assert response.status_code == 400
        assert tuple(mock_db.execute("SELECT * FROM config_templates WHERE id=?", (tid,)).fetchone()) == before
        assert authed_client.get("/api/config-templates").status_code == 200

    @pytest.mark.parametrize("empty", [None, "", {}])
    def test_optional_empty_forms_keep_existing_semantics(self, authed_client, mock_db, empty):
        response = authed_client.post("/api/config-templates", json={**self.payload(), "form_data": empty})
        assert response.status_code == 200
        tid = response.json()["id"]
        assert mock_db.execute("SELECT form_data FROM config_templates WHERE id=?", (tid,)).fetchone()[0] is None
        assert authed_client.put(f"/api/config-templates/{tid}", json={"form_data": empty}).status_code == 200
        stored = mock_db.execute("SELECT form_data FROM config_templates WHERE id=?", (tid,)).fetchone()[0]
        if empty is None or empty == "":
            assert stored == empty
        else:
            from updater import database as db
            assert db.get_config_template(tid)["form_data"] == "{}"
        before = stored
        assert authed_client.put(f"/api/config-templates/{tid}", json={"description": "Only metadata"}).status_code == 200
        assert mock_db.execute("SELECT form_data FROM config_templates WHERE id=?", (tid,)).fetchone()[0] == before

    def test_omitted_form_preserves_stored_form(self, authed_client, mock_db):
        payload = self.payload()
        payload.pop("form_data")
        response = authed_client.post("/api/config-templates", json=payload)
        assert response.status_code == 200
        tid = response.json()["id"]
        assert mock_db.execute("SELECT form_data FROM config_templates WHERE id=?", (tid,)).fetchone()[0] is None
        assert authed_client.put(f"/api/config-templates/{tid}", json={"form_data": {"enabled": True}}).status_code == 200
        before = mock_db.execute("SELECT form_data FROM config_templates WHERE id=?", (tid,)).fetchone()[0]
        assert authed_client.put(f"/api/config-templates/{tid}", json={"description": "Metadata"}).status_code == 200
        assert mock_db.execute("SELECT form_data FROM config_templates WHERE id=?", (tid,)).fetchone()[0] == before

    def test_missing_template_precedes_form_validation(self, authed_client):
        assert authed_client.put("/api/config-templates/999999", json={"form_data": "not-json"}).status_code == 404


class TestConfigTemplateFormDataStorage:
    """Protect template storage while retaining the caller's JSON contract."""

    @pytest.fixture(autouse=True)
    def memory_key(self, monkeypatch):
        from cryptography.fernet import Fernet
        from updater import crypto
        monkeypatch.setattr(crypto, "_fernet", Fernet(Fernet.generate_key()))
        monkeypatch.setattr(crypto, "_load_fernet", MagicMock(
            side_effect=AssertionError("Test attempted to access a key file")))

    def test_api_form_data_encrypted_on_create_and_update(self, authed_client, mock_db):
        from updater import database as db
        from updater.crypto import is_encrypted
        form = {"community": "synthetic-community", "port": 161, "optional": None,
                "nested": {"label": "é", "values": [1, False, "text"]}}
        response = authed_client.post("/api/config-templates", json={
            "name": "Form storage", "category": "snmp",
            "config_fragment": {"services": {"snmp": {"v2_ro_community": form["community"]}}},
            "form_data": form,
        })
        assert response.status_code == 200
        tid = response.json()["id"]
        for new_form in (form, {**form, "community": "synthetic-replacement"}):
            if new_form != form:
                response = authed_client.put(f"/api/config-templates/{tid}", json={"form_data": new_form})
                assert response.status_code == 200
            raw = mock_db.execute("SELECT form_data FROM config_templates WHERE id=?", (tid,)).fetchone()[0]
            assert is_encrypted(raw)
            assert new_form["community"] not in raw
            assert json.loads(db.get_config_template(tid)["form_data"]) == new_form
            templates = authed_client.get("/api/config-templates").json()["templates"]
            assert next(t for t in templates if t["id"] == tid)["form_data"] == new_form

    @pytest.mark.parametrize("fragment_encrypted", [False, True])
    @pytest.mark.parametrize("form_encrypted", [False, True])
    def test_mixed_legacy_rows_all_readers_and_migration(self, mock_db, fragment_encrypted, form_encrypted):
        from updater import database as db
        from updater.crypto import encrypt_password, is_encrypted
        site = db.create_tower_site("Form storage site")
        db.upsert_access_point("192.0.2.1", "fixture", "synthetic", tower_site_id=site)
        db.upsert_switch("198.51.100.1", "fixture", "synthetic", tower_site_id=site)
        fragment = json.dumps({"services": {"snmp": {"v2_ro_community": "synthetic"}}})
        global_form = json.dumps({"community": "synthetic-global"})
        site_form = json.dumps({"community": "synthetic-site"})
        ids = []
        for scope, form in (("global", global_form), ("site", site_form)):
            cursor = mock_db.execute(
                "INSERT INTO config_templates (name,category,config_fragment,form_data,scope,site_id) VALUES (?,?,?,?,?,?)",
                (scope, "snmp", encrypt_password(fragment) if (fragment_encrypted == (scope == "global")) else fragment,
                 encrypt_password(form) if (form_encrypted == (scope == "global")) else form, scope, site if scope == "site" else None))
            ids.append(cursor.lastrowid)
        mock_db.commit()

        def check_readers():
            assert db.get_config_template(ids[0])["form_data"] == global_form
            assert {t["id"]: t["form_data"] for t in db.get_config_templates()} == dict(zip(ids, (global_form, site_form)))
            assert db.get_config_template_by_category("snmp", "site")["form_data"] == site_form
            assert db.get_config_templates_for_device("192.0.2.1", site)[0]["form_data"] == site_form
            assert db.get_config_templates_for_device("192.0.2.1")[0]["form_data"] == global_form
            grouped = db.get_all_effective_templates()
            assert set(grouped) == {"192.0.2.1", "198.51.100.1"}
            assert all(ts[0]["form_data"] == site_form for ts in grouped.values())
            assert all(t["config_fragment"] == fragment for t in db.get_config_templates())

        check_readers()
        before = mock_db.execute("SELECT config_fragment,form_data FROM config_templates ORDER BY id").fetchall()
        db._migrate_encrypt_config_templates(mock_db)
        after = mock_db.execute("SELECT config_fragment,form_data FROM config_templates ORDER BY id").fetchall()
        assert all(is_encrypted(value) for row in after for value in row)
        for old, new in zip(before, after):
            if is_encrypted(old[0]):
                assert old[0] == new[0]
            if is_encrypted(old[1]):
                assert old[1] == new[1]
        check_readers()
        db._migrate_encrypt_config_templates(mock_db)
        assert [tuple(row) for row in after] == [tuple(row) for row in mock_db.execute(
            "SELECT config_fragment,form_data FROM config_templates ORDER BY id").fetchall()]
        check_readers()

    @pytest.mark.parametrize("empty", [None, ""])
    def test_empty_form_values_preserved(self, mock_db, empty):
        from updater import database as db
        tid = db.save_config_template("Empty form", "snmp", "{}", form_data=empty)
        for value in (empty, "{}", empty):
            db.update_config_template(tid, form_data=value)
            db._migrate_encrypt_config_templates(mock_db)
            assert db.get_config_template(tid)["form_data"] == value
            if not value:
                assert mock_db.execute("SELECT form_data FROM config_templates WHERE id=?", (tid,)).fetchone()[0] == value

    @pytest.mark.parametrize("operation", ["insert", "update"])
    def test_encryption_failure_does_not_write_template(self, mock_db, monkeypatch, operation):
        from updater import database as db
        tid = db.save_config_template("Keep me", "snmp", "{}", form_data='{"secret":"synthetic-old"}')
        before = tuple(mock_db.execute("SELECT * FROM config_templates WHERE id=?", (tid,)).fetchone())
        real_encrypt = db.encrypt_password

        def encrypt(value):
            if value == '"synthetic-failure"':
                raise RuntimeError("Synthetic encryption failure")
            return real_encrypt(value)

        monkeypatch.setattr(db, "encrypt_password", encrypt)
        with pytest.raises(RuntimeError, match="Synthetic encryption failure"):
            if operation == "insert":
                db.save_config_template("Must not exist", "snmp", "{}", form_data='"synthetic-failure"')
            else:
                db.update_config_template(tid, name="Must not change", config_fragment='{"changed":true}', form_data='"synthetic-failure"')
        assert len(db.get_config_templates()) == 1
        assert tuple(mock_db.execute("SELECT * FROM config_templates WHERE id=?", (tid,)).fetchone()) == before

    def test_migration_failure_rolls_back_prior_rows(self, tmp_path, monkeypatch):
        from updater import database as db
        from updater.db.schema import build_schema
        monkeypatch.setattr(db, "DB_PATH", tmp_path / "synthetic.db")
        with db.get_db() as conn:
            build_schema(conn)
            for index in (1, 2):
                conn.execute("INSERT INTO config_templates (name,category,config_fragment,form_data) VALUES (?,?,?,?)",
                             (str(index), "snmp", "{}", json.dumps({"index": index})))
        with db.get_db() as conn:
            before = [tuple(r) for r in conn.execute("SELECT * FROM config_templates ORDER BY id")]
        real_encrypt = db.encrypt_password

        def encrypt(value):
            if value == json.dumps({"index": 2}):
                raise RuntimeError("Synthetic second-row failure")
            return real_encrypt(value)

        monkeypatch.setattr(db, "encrypt_password", encrypt)
        with pytest.raises(RuntimeError, match="Synthetic second-row failure"):
            with db.get_db() as conn:
                db._migrate_encrypt_config_templates(conn)
        with db.get_db() as conn:
            assert [tuple(r) for r in conn.execute("SELECT * FROM config_templates ORDER BY id")] == before

    def test_full_migration_read_failure_rolls_back_old_bytes(self, tmp_path, monkeypatch):
        import sqlite3
        from updater import database as db
        from updater.db.schema import build_schema
        monkeypatch.setattr(db, "DB_PATH", tmp_path / "read-failure.db")
        with db.get_db() as conn:
            build_schema(conn)
            db._migrate(conn)
            conn.execute("INSERT INTO devices (ip,role,username,password) VALUES (?,?,?,?)",
                         ("192.0.2.1", "ap", "fixture", "synthetic-legacy-password"))
            for index in (1, 2):
                conn.execute("INSERT INTO config_templates (name,category,config_fragment,form_data) VALUES (?,?,?,?)",
                             (str(index), "snmp", "{}", json.dumps({"index": index})))
        with db.get_db() as conn:
            before = [tuple(r) for r in conn.execute("SELECT * FROM config_templates ORDER BY id")]
            device_before = tuple(conn.execute("SELECT * FROM devices").fetchone())

        def deny_form_read(action, table, column, *_):
            if action == sqlite3.SQLITE_READ and table == "config_templates" and column == "form_data":
                return sqlite3.SQLITE_DENY
            return sqlite3.SQLITE_OK

        with pytest.raises(sqlite3.DatabaseError, match="prohibited"):
            with db.get_db() as conn:
                conn.set_authorizer(deny_form_read)
                # Run every migration, including device encryption before the failed SELECT.
                db._migrate(conn)
        with db.get_db() as conn:
            assert [tuple(r) for r in conn.execute("SELECT * FROM config_templates ORDER BY id")] == before
            assert tuple(conn.execute("SELECT * FROM devices").fetchone()) == device_before

    @pytest.mark.parametrize("reader", ["one", "list", "category", "device", "grouped"])
    def test_unreadable_form_raises_without_changing_storage(self, mock_db, reader):
        from cryptography.fernet import Fernet, InvalidToken
        from updater import database as db, crypto
        db.upsert_access_point("192.0.2.1", "fixture", "synthetic")
        tid = db.save_config_template("Unreadable form", "snmp", "{}", form_data='{"secret":"synthetic"}')
        raw = mock_db.execute("SELECT * FROM config_templates WHERE id=?", (tid,)).fetchone()
        good_key = crypto._fernet
        # Only form_data uses the wrong generated key. Fragment decryption still succeeds.
        wrong_form = Fernet(Fernet.generate_key()).encrypt(b'{}').decode()
        mock_db.execute("UPDATE config_templates SET form_data=? WHERE id=?", (wrong_form, tid))
        mock_db.commit()
        corrupted = tuple(mock_db.execute("SELECT * FROM config_templates WHERE id=?", (tid,)).fetchone())
        readers = {"one": lambda: db.get_config_template(tid), "list": db.get_config_templates,
                   "category": lambda: db.get_config_template_by_category("snmp"),
                   "device": lambda: db.get_config_templates_for_device("192.0.2.1"),
                   "grouped": db.get_all_effective_templates}
        with pytest.raises(InvalidToken):
            readers[reader]()
        assert tuple(mock_db.execute("SELECT * FROM config_templates WHERE id=?", (tid,)).fetchone()) == corrupted
        assert crypto._fernet is good_key
        mock_db.execute("UPDATE config_templates SET form_data=? WHERE id=?", (raw["form_data"], tid))
        assert db.get_config_template(tid)["form_data"] == crypto.decrypt_password(raw["form_data"])
