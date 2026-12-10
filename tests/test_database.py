"""Tests for updater.database."""

import json
import sqlite3
from datetime import datetime, timedelta
from pathlib import Path
from unittest.mock import patch

import pytest

from updater import database as db
from updater.db.schema import build_schema
from updater.database import _migrate_identity


def test_audit_log_fields_migrate_and_validate(tmp_path, monkeypatch):
    monkeypatch.setattr(db, "DB_PATH", tmp_path / "manager.db")
    with sqlite3.connect(db.DB_PATH) as conn:
        conn.execute("CREATE TABLE audit_log (id INTEGER PRIMARY KEY, username TEXT NOT NULL, action TEXT NOT NULL, target_type TEXT, target_id TEXT, details TEXT, ip_address TEXT, created_at TEXT DEFAULT CURRENT_TIMESTAMP)")
        conn.execute("INSERT INTO audit_log (username, action) VALUES ('legacy', 'old')")

    db.init_db()
    db.init_db()
    legacy = next(row for row in db.get_audit_log() if row["action"] == "old")
    assert legacy["actor_type"] is None
    assert legacy["result"] is None
    db.log_audit("legacy", "positional", None, None, None, None)
    db.log_audit("operator", "updated", actor_type="user", result="success")
    rows = db.get_audit_log()
    validated = next(row for row in rows if row["action"] == "updated")
    assert validated["actor_type"] == "user"
    assert validated["result"] == "success"
    assert next(row for row in rows if row["action"] == "positional")["result"] is None

    for field, value in (("actor_type", "unknown"), ("result", "unknown")):
        with pytest.raises(ValueError):
            db.log_audit("operator", "invalid", **{field: value})
    assert db.get_audit_log_count(action="invalid") == 0


def test_log_audit_uses_supplied_connection_without_owning_transaction(tmp_path, monkeypatch):
    monkeypatch.setattr(db, "DB_PATH", tmp_path / "manager.db")
    db.init_db()
    with db.get_db() as conn:
        conn.execute("BEGIN IMMEDIATE")
        db.log_audit("operator", "owned", actor_type="user", result="success", connection=conn)
        assert conn.in_transaction
        assert conn.execute("SELECT COUNT(*) FROM audit_log WHERE action = 'owned'").fetchone()[0] == 1
        conn.rollback()
        assert conn.in_transaction is False
    assert db.get_audit_log_count(action="owned") == 0


def test_firmware_window_closure_is_durable_and_irreversible(tmp_path, monkeypatch):
    monkeypatch.setattr(db, "DB_PATH", tmp_path / "manager.db")
    db.init_db()
    key = ("firmware", "2026-12-05")
    assert not db.is_window_closed(key)
    db.set_window_closed(key)
    db.set_window_closed(key)
    with db.get_db() as conn:
        assert conn.execute("SELECT COUNT(*) FROM firmware_window_closures").fetchone()[0] == 1
    assert db.is_window_closed(key)
    db.init_db()
    assert db.is_window_closed(key)
    assert not hasattr(db, "clear_window_closed")


def test_firmware_window_closure_read_error_raises(monkeypatch):
    def fail_db():
        raise sqlite3.OperationalError("read failed")
    monkeypatch.setattr(db, "get_db", fail_db)
    with pytest.raises(sqlite3.OperationalError, match="read failed"):
        db.is_window_closed(("firmware", "2026-12-05"))


def test_identity_migration_preserves_legacy_rows_and_is_repeatable():
    conn = sqlite3.connect(":memory:")
    conn.row_factory = sqlite3.Row
    conn.executescript("""
        CREATE TABLE devices (
            id INTEGER PRIMARY KEY, ip TEXT NOT NULL UNIQUE, mac TEXT,
            username TEXT NOT NULL, password TEXT NOT NULL,
            created_at TEXT, last_seen TEXT
        );
        CREATE TABLE device_update_history (
            id INTEGER PRIMARY KEY, device_id INTEGER, ip TEXT, status TEXT
        );
        INSERT INTO devices VALUES (7, '192.0.2.70', '00:11:22:33:44:55',
                                    'admin', 'encrypted-value', '2025-01-01', NULL);
        INSERT INTO device_update_history VALUES (9, 7, '192.0.2.70', 'success');
    """)
    _migrate_identity(conn)
    _migrate_identity(conn)
    assert tuple(conn.execute(
        "SELECT id,ip,username,password,uid,uid_source,address_generation FROM devices"
    ).fetchone()) == (
        7, "192.0.2.70", "admin", "encrypted-value", "legacy-ip:192.0.2.70", "ip_legacy", 0
    )
    assert tuple(conn.execute(
        "SELECT device_id,ip,status FROM device_update_history"
    ).fetchone()) == (7, "192.0.2.70", "success")
    assert tuple(conn.execute(
        "SELECT device_id,mac,interface FROM device_macs"
    ).fetchone()) == (7, "00:11:22:33:44:55", "legacy")
    conn.close()


def test_schema_leaves_legacy_firmware_holds_inert_and_does_not_create_them():
    new_db = sqlite3.connect(":memory:")
    build_schema(new_db)
    assert new_db.execute(
        "SELECT name FROM sqlite_master WHERE type='table' AND name='firmware_window_holds'"
    ).fetchone() is None
    assert new_db.execute(
        "SELECT name FROM sqlite_master WHERE type='table' AND name='firmware_window_stops'"
    ).fetchone() is not None

    old_db = sqlite3.connect(":memory:")
    old_db.execute(
        "CREATE TABLE firmware_window_holds "
        "(window_key TEXT PRIMARY KEY, job_id TEXT, device_ip TEXT, reason TEXT, held_at TEXT)"
    )
    old_db.execute(
        "INSERT INTO firmware_window_holds VALUES ('window', 'job', '192.0.2.1', 'reason', 'time')"
    )
    build_schema(old_db)
    assert tuple(old_db.execute("SELECT * FROM firmware_window_holds").fetchone()) == (
        "window", "job", "192.0.2.1", "reason", "time"
    )


def test_retired_radius_rollout_tables_are_absent_after_schema_setup():
    fresh_db = sqlite3.connect(":memory:")
    build_schema(fresh_db)
    db._migrate(fresh_db)

    old_db = sqlite3.connect(":memory:")
    old_db.executescript("""
        CREATE TABLE radius_rollouts (id INTEGER PRIMARY KEY);
        CREATE TABLE radius_rollout_devices (id INTEGER PRIMARY KEY, rollout_id INTEGER);
    """)
    build_schema(old_db)
    db._migrate(old_db)

    for conn in (fresh_db, old_db):
        tables = {row[0] for row in conn.execute(
            "SELECT name FROM sqlite_master WHERE type='table'"
        )}
        assert "radius_rollouts" not in tables
        assert "radius_rollout_devices" not in tables
        assert "device_groups" in tables
        conn.close()


def test_retired_radius_tables_are_absent_after_schema_setup():
    retired_tables = ("radius_users", "radius_auth_log", "radius_client_overrides")
    fresh_db = sqlite3.connect(":memory:")
    build_schema(fresh_db)
    db._migrate(fresh_db)

    old_db = sqlite3.connect(":memory:")
    old_db.executescript("""
        CREATE TABLE radius_users (id INTEGER PRIMARY KEY);
        CREATE TABLE radius_auth_log (id INTEGER PRIMARY KEY);
        CREATE TABLE radius_client_overrides (id INTEGER PRIMARY KEY);
    """)
    build_schema(old_db)
    db._migrate(old_db)

    for conn in (fresh_db, old_db):
        tables = {row[0] for row in conn.execute(
            "SELECT name FROM sqlite_master WHERE type='table'"
        )}
        assert tables.isdisjoint(retired_tables)
        conn.close()


def test_init_db_removes_retired_radius_settings_from_upgraded_database(tmp_path, monkeypatch):
    db_path = tmp_path / "manager.db"
    conn = sqlite3.connect(db_path)
    conn.execute("CREATE TABLE settings (key TEXT PRIMARY KEY, value TEXT NOT NULL)")
    conn.executemany(
        "INSERT INTO settings (key, value) VALUES (?, ?)",
        [
            ("builtin_radius_secret", "legacy-plaintext-secret"),
            ("builtin_radius_secret_updated_at", "2025-01-01"),
            ("radius_server_secret", "encrypted-or-plaintext"),
            ("radius_server_ldap_bind_password", "legacy-bind-password"),
            ("radius_secret", "keep-this-setting"),
        ],
    )
    conn.commit()
    conn.close()

    monkeypatch.setattr(db, "DB_PATH", db_path)
    db.init_db()

    with sqlite3.connect(db_path) as conn:
        keys = {row[0] for row in conn.execute("SELECT key FROM settings")}
    assert not any(key.startswith(("builtin_radius_", "radius_server_")) for key in keys)
    assert "radius_secret" in keys


def test_init_db_preserves_existing_device_group_rows(tmp_path, monkeypatch):
    db_path = tmp_path / "manager.db"
    conn = sqlite3.connect(db_path)
    conn.execute("""CREATE TABLE device_groups (
        id INTEGER PRIMARY KEY AUTOINCREMENT,
        name TEXT NOT NULL UNIQUE,
        description TEXT,
        filter_json TEXT,
        created_at TEXT DEFAULT CURRENT_TIMESTAMP,
        updated_at TEXT DEFAULT CURRENT_TIMESTAMP
    )""")
    conn.execute(
        "INSERT INTO device_groups (name, description, filter_json) VALUES (?, ?, ?)",
        ("legacy group", "kept", '{"device_type":"ap"}'),
    )
    conn.commit()
    conn.close()

    monkeypatch.setattr(db, "DB_PATH", db_path)
    db.init_db()

    with sqlite3.connect(db_path) as conn:
        assert conn.execute(
            "SELECT name FROM sqlite_master WHERE type='table' AND name='device_groups'"
        ).fetchone() is not None
        assert tuple(conn.execute(
            "SELECT name, description, filter_json FROM device_groups"
        ).fetchone()) == ("legacy group", "kept", '{"device_type":"ap"}')


class TestTowerSites:
    def test_create_and_get(self, mock_db):
        site_id = db.create_tower_site("Site A", "Location A", 40.0, -90.0)
        assert site_id is not None
        site = db.get_tower_site(site_id)
        assert site["name"] == "Site A"
        assert site["location"] == "Location A"

    def test_list(self, mock_db):
        db.create_tower_site("Site B")
        db.create_tower_site("Site A")
        sites = db.get_tower_sites()
        assert len(sites) == 2
        assert sites[0]["name"] == "Site A"  # ordered by name

    def test_update(self, mock_db):
        site_id = db.create_tower_site("Old Name")
        db.update_tower_site(site_id, name="New Name")
        site = db.get_tower_site(site_id)
        assert site["name"] == "New Name"

    def test_delete(self, mock_db):
        site_id = db.create_tower_site("ToDelete")
        db.delete_tower_site(site_id)
        assert db.get_tower_site(site_id) is None

    def test_unique_constraint(self, mock_db):
        db.create_tower_site("Unique")
        with pytest.raises(Exception, match="UNIQUE"):
            db.create_tower_site("Unique")


class TestAccessPoints:
    def test_create_and_list(self, mock_db):
        ap_id = db.upsert_access_point("10.0.0.1", "root", "pass")
        assert ap_id is not None
        aps = db.get_access_points(enabled_only=False)
        assert len(aps) == 1
        assert aps[0]["ip"] == "10.0.0.1"

    def test_upsert_updates(self, mock_db):
        db.upsert_access_point("10.0.0.1", "root", "pass")
        db.upsert_access_point("10.0.0.1", "admin", "newpass")
        aps = db.get_access_points(enabled_only=False)
        assert len(aps) == 1
        assert aps[0]["username"] == "admin"

    def test_filter_by_site(self, mock_db):
        site_id = db.create_tower_site("TestSite")
        db.upsert_access_point("10.0.0.1", "root", "pass", site_id)
        db.upsert_access_point("10.0.0.2", "root", "pass")
        aps = db.get_access_points(tower_site_id=site_id, enabled_only=False)
        assert len(aps) == 1
        assert aps[0]["ip"] == "10.0.0.1"

    def test_enabled_only(self, mock_db):
        db.upsert_access_point("10.0.0.1", "root", "pass")
        # Disable the first AP via direct update, then upsert to set enabled=0
        db.upsert_access_point("10.0.0.1", "root", "pass", enabled=0)
        db.upsert_access_point("10.0.0.2", "root", "pass")
        aps = db.get_access_points(enabled_only=True)
        assert len(aps) == 1
        assert aps[0]["ip"] == "10.0.0.2"

    def test_delete(self, mock_db):
        db.upsert_access_point("10.0.0.1", "root", "pass")
        db.delete_access_point("10.0.0.1")
        assert db.get_access_point("10.0.0.1") is None


class TestDeleteDeviceCascade:
    """Issue #56: deleting a device should cascade-clean audit/history rows
    keyed by IP so they don't leak into a future device that reuses the IP."""

    def _seed_history_rows(self, mock_db, ip: str):
        mock_db.execute(
            "INSERT INTO config_enforce_log (ip, status) VALUES (?, 'compliant')",
            (ip,),
        )
        mock_db.execute(
            "INSERT INTO device_update_history (ip, role, status) "
            "VALUES (?, 'ap', 'success')",
            (ip,),
        )
        mock_db.execute(
            "INSERT INTO device_uptime_events (ip, device_type, event, occurred_at) "
            "VALUES (?, 'ap', 'up', '2026-01-01T00:00:00')",
            (ip,),
        )
        mock_db.commit()

    def _count(self, mock_db, table: str, ip: str) -> int:
        return mock_db.execute(
            f"SELECT COUNT(*) FROM {table} WHERE ip = ?", (ip,)
        ).fetchone()[0]

    def test_delete_device_purges_audit_history_rows(self, mock_db):
        db.upsert_access_point("10.0.0.1", "root", "pass")
        self._seed_history_rows(mock_db, "10.0.0.1")
        # Sanity: rows exist before delete
        assert self._count(mock_db, "config_enforce_log", "10.0.0.1") == 1
        assert self._count(mock_db, "device_update_history", "10.0.0.1") == 1
        assert self._count(mock_db, "device_uptime_events", "10.0.0.1") == 1

        db.delete_access_point("10.0.0.1")

        assert self._count(mock_db, "config_enforce_log", "10.0.0.1") == 0
        assert self._count(mock_db, "device_update_history", "10.0.0.1") == 0
        assert self._count(mock_db, "device_uptime_events", "10.0.0.1") == 0

    def test_delete_ap_also_purges_cpe_history_rows(self, mock_db):
        db.upsert_access_point("10.0.0.1", "root", "pass")
        db.upsert_cpe("10.0.0.1", {"ip": "1.1.1.1"})
        self._seed_history_rows(mock_db, "10.0.0.1")
        self._seed_history_rows(mock_db, "1.1.1.1")

        db.delete_access_point("10.0.0.1")

        # CPE history is gone too — the CPE rode along when its parent AP
        # was deleted, so its audit trail should not orphan
        for table in (
            "config_enforce_log",
            "device_update_history",
            "device_uptime_events",
        ):
            assert self._count(mock_db, table, "10.0.0.1") == 0
            assert self._count(mock_db, table, "1.1.1.1") == 0

    def test_delete_does_not_touch_other_devices_history(self, mock_db):
        db.upsert_access_point("10.0.0.1", "root", "pass")
        db.upsert_access_point("10.0.0.2", "root", "pass")
        self._seed_history_rows(mock_db, "10.0.0.1")
        self._seed_history_rows(mock_db, "10.0.0.2")

        db.delete_access_point("10.0.0.1")

        # Other device's rows untouched
        assert self._count(mock_db, "config_enforce_log", "10.0.0.2") == 1
        assert self._count(mock_db, "device_update_history", "10.0.0.2") == 1
        assert self._count(mock_db, "device_uptime_events", "10.0.0.2") == 1

    def test_delete_preserves_config_recycle_bin(self, mock_db):
        """device_configs intentionally uses soft-delete (recycle bin),
        not hard-delete — make sure the cascade fix didn't break that."""
        import json
        db.upsert_access_point("10.0.0.1", "root", "pass")
        mock_db.execute(
            "INSERT INTO device_configs (ip, config_json, config_hash) VALUES (?, ?, ?)",
            ("10.0.0.1", json.dumps({"x": 1}), "h1"),
        )
        mock_db.commit()

        db.delete_access_point("10.0.0.1")

        # Row still exists, but with deleted_at set (recycle bin)
        row = mock_db.execute(
            "SELECT deleted_at FROM device_configs WHERE ip = '10.0.0.1'"
        ).fetchone()
        assert row is not None
        assert row["deleted_at"] is not None


class TestCleanupOrphanedDeviceData:
    """Issue #56: one-time migration script that purges audit rows whose
    device was deleted before the cascade fix landed."""

    def test_cleanup_removes_orphaned_rows_only(self, tmp_path):
        # Build a fresh sqlite DB on disk so the script can open it directly.
        import sqlite3
        from scripts.cleanup_orphaned_device_data import cleanup

        db_path = tmp_path / "sixtyops.db"
        conn = sqlite3.connect(str(db_path))
        conn.executescript("""
            CREATE TABLE devices (ip TEXT PRIMARY KEY);
            CREATE TABLE config_enforce_log (id INTEGER PRIMARY KEY AUTOINCREMENT, ip TEXT, status TEXT);
            CREATE TABLE device_update_history (id INTEGER PRIMARY KEY AUTOINCREMENT, ip TEXT, role TEXT, status TEXT);
            CREATE TABLE device_uptime_events (id INTEGER PRIMARY KEY AUTOINCREMENT, ip TEXT, device_type TEXT, event TEXT, occurred_at TEXT);
        """)
        conn.execute("INSERT INTO devices (ip) VALUES ('10.0.0.1')")
        # 10.0.0.1 is live — these rows should stay
        conn.execute("INSERT INTO config_enforce_log (ip, status) VALUES ('10.0.0.1', 'ok')")
        conn.execute("INSERT INTO device_update_history (ip, role, status) VALUES ('10.0.0.1', 'ap', 'success')")
        conn.execute("INSERT INTO device_uptime_events (ip, device_type, event, occurred_at) VALUES ('10.0.0.1', 'ap', 'up', '2026-01-01')")
        # 10.0.0.99 is orphaned — these rows should be deleted
        conn.execute("INSERT INTO config_enforce_log (ip, status) VALUES ('10.0.0.99', 'ok')")
        conn.execute("INSERT INTO device_update_history (ip, role, status) VALUES ('10.0.0.99', 'ap', 'success')")
        conn.execute("INSERT INTO device_uptime_events (ip, device_type, event, occurred_at) VALUES ('10.0.0.99', 'ap', 'up', '2026-01-01')")
        conn.commit()
        conn.close()

        counts = cleanup(db_path, dry_run=False)
        assert counts == {
            "config_enforce_log": 1,
            "device_update_history": 1,
            "device_uptime_events": 1,
        }

        # Verify only the orphan rows were removed
        verify = sqlite3.connect(str(db_path))
        for table in ("config_enforce_log", "device_update_history", "device_uptime_events"):
            rows = verify.execute(f"SELECT ip FROM {table}").fetchall()
            assert rows == [("10.0.0.1",)], f"{table} should keep only the live IP"
        verify.close()

    def test_cleanup_dry_run_modifies_nothing(self, tmp_path):
        import sqlite3
        from scripts.cleanup_orphaned_device_data import cleanup

        db_path = tmp_path / "sixtyops.db"
        conn = sqlite3.connect(str(db_path))
        conn.executescript("""
            CREATE TABLE devices (ip TEXT PRIMARY KEY);
            CREATE TABLE config_enforce_log (id INTEGER PRIMARY KEY AUTOINCREMENT, ip TEXT, status TEXT);
            CREATE TABLE device_update_history (id INTEGER PRIMARY KEY AUTOINCREMENT, ip TEXT, role TEXT, status TEXT);
            CREATE TABLE device_uptime_events (id INTEGER PRIMARY KEY AUTOINCREMENT, ip TEXT, device_type TEXT, event TEXT, occurred_at TEXT);
        """)
        conn.execute("INSERT INTO config_enforce_log (ip, status) VALUES ('10.0.0.99', 'ok')")
        conn.commit()
        conn.close()

        counts = cleanup(db_path, dry_run=True)
        assert counts["config_enforce_log"] == 1

        verify = sqlite3.connect(str(db_path))
        n = verify.execute("SELECT COUNT(*) FROM config_enforce_log").fetchone()[0]
        assert n == 1, "dry-run should not delete anything"
        verify.close()


class TestUpdateDeviceConfigPollStatus:
    """Issue #52: per-device config-poll outcome should be persisted so the
    UI can show *why* a device's config is missing instead of hiding it."""

    def test_records_status_and_error(self, mock_db):
        db.upsert_access_point("10.0.0.1", "root", "pass")
        db.update_device_config_poll_status("10.0.0.1", "timeout", "request timed out")
        row = mock_db.execute(
            "SELECT last_config_poll_status, last_config_poll_error, last_config_poll_at "
            "FROM devices WHERE ip = '10.0.0.1'"
        ).fetchone()
        assert row["last_config_poll_status"] == "timeout"
        assert row["last_config_poll_error"] == "request timed out"
        assert row["last_config_poll_at"] is not None

    def test_overwrite_on_subsequent_calls(self, mock_db):
        db.upsert_access_point("10.0.0.1", "root", "pass")
        db.update_device_config_poll_status("10.0.0.1", "http_status", "HTTP 401")
        db.update_device_config_poll_status("10.0.0.1", "ok", None)
        row = mock_db.execute(
            "SELECT last_config_poll_status, last_config_poll_error "
            "FROM devices WHERE ip = '10.0.0.1'"
        ).fetchone()
        assert row["last_config_poll_status"] == "ok"
        assert row["last_config_poll_error"] is None

    def test_unknown_ip_is_silent_noop(self, mock_db):
        # No matching row in devices — should not raise
        db.update_device_config_poll_status("10.99.99.99", "timeout", "x")

    def test_records_outcome_for_cpe(self, mock_db):
        # CPEs live in cpe_cache, not devices — but the same caller should be
        # able to record a poll outcome without knowing the role.
        db.upsert_cpe("10.0.0.1", {"ip": "1.1.1.1", "signal_health": "green"})
        db.update_device_config_poll_status("1.1.1.1", "auth", "login failed")
        row = mock_db.execute(
            "SELECT last_config_poll_status, last_config_poll_error, last_config_poll_at "
            "FROM cpe_cache WHERE ip = '1.1.1.1'"
        ).fetchone()
        assert row["last_config_poll_status"] == "auth"
        assert row["last_config_poll_error"] == "login failed"
        assert row["last_config_poll_at"] is not None

    def test_cpe_outcome_overwrites(self, mock_db):
        db.upsert_cpe("10.0.0.1", {"ip": "1.1.1.1"})
        db.update_device_config_poll_status("1.1.1.1", "timeout", "request timed out")
        db.update_device_config_poll_status("1.1.1.1", "ok", None)
        row = mock_db.execute(
            "SELECT last_config_poll_status, last_config_poll_error "
            "FROM cpe_cache WHERE ip = '1.1.1.1'"
        ).fetchone()
        assert row["last_config_poll_status"] == "ok"
        assert row["last_config_poll_error"] is None

    def test_does_not_cross_contaminate(self, mock_db):
        # If an IP exists only as a CPE, the devices table must not be touched.
        # If an IP exists only as an AP, cpe_cache must not be touched.
        db.upsert_access_point("10.0.0.1", "root", "pass")
        db.upsert_cpe("10.0.0.1", {"ip": "2.2.2.2"})
        db.update_device_config_poll_status("10.0.0.1", "ok", None)  # AP
        db.update_device_config_poll_status("2.2.2.2", "timeout", "x")  # CPE
        ap_row = mock_db.execute(
            "SELECT last_config_poll_status FROM devices WHERE ip = '10.0.0.1'"
        ).fetchone()
        cpe_ap = mock_db.execute(
            "SELECT last_config_poll_status FROM cpe_cache WHERE ip = '10.0.0.1'"
        ).fetchone()
        cpe_row = mock_db.execute(
            "SELECT last_config_poll_status FROM cpe_cache WHERE ip = '2.2.2.2'"
        ).fetchone()
        assert ap_row["last_config_poll_status"] == "ok"
        assert cpe_ap is None  # AP IP must not appear in cpe_cache
        assert cpe_row["last_config_poll_status"] == "timeout"


class TestGetAllLatestConfigsPollOutcome:
    """`get_all_latest_configs` should join the per-device poll outcome onto
    each row so the Config tab can show "last successful poll" alongside the
    snapshot capture time (`fetched_at`)."""

    def test_includes_devices_poll_outcome(self, mock_db):
        db.upsert_access_point("10.0.0.1", "root", "pass")
        db.save_device_config("10.0.0.1", "{}", "hash-ap", model="TNA-301")
        db.update_device_config_poll_status("10.0.0.1", "ok", None)

        configs = db.get_all_latest_configs()
        assert "10.0.0.1" in configs
        row = configs["10.0.0.1"]
        assert row["config_hash"] == "hash-ap"
        assert row["fetched_at"] is not None
        assert row["last_config_poll_at"] is not None
        assert row["last_config_poll_status"] == "ok"
        assert row["last_config_poll_error"] is None

    def test_includes_cpe_poll_outcome(self, mock_db):
        db.upsert_access_point("10.0.0.1", "root", "pass")
        db.upsert_cpe("10.0.0.1", {"ip": "1.1.1.1"})
        db.save_device_config("1.1.1.1", "{}", "hash-cpe", model="TNA-303L-65")
        db.update_device_config_poll_status("1.1.1.1", "timeout", "request timed out")

        configs = db.get_all_latest_configs()
        assert "1.1.1.1" in configs
        row = configs["1.1.1.1"]
        assert row["config_hash"] == "hash-cpe"
        assert row["last_config_poll_status"] == "timeout"
        assert row["last_config_poll_error"] == "request timed out"
        assert row["last_config_poll_at"] is not None

    def test_missing_poll_outcome_yields_none(self, mock_db):
        # Snapshot exists, but the device was never poll-tracked (e.g.
        # legacy data from before issue #52). Row should still appear; the
        # poll-outcome columns are simply NULL.
        db.upsert_access_point("10.0.0.1", "root", "pass")
        db.save_device_config("10.0.0.1", "{}", "hash-ap", model="TNA-301")

        configs = db.get_all_latest_configs()
        row = configs["10.0.0.1"]
        assert row["fetched_at"] is not None
        assert row["last_config_poll_at"] is None
        assert row["last_config_poll_status"] is None
        assert row["last_config_poll_error"] is None


class TestCPECache:
    def test_upsert_and_get(self, mock_db):
        db.upsert_cpe("10.0.0.1", {"ip": "1.1.1.1", "signal_health": "green"})
        cpes = db.get_cpes_for_ap("10.0.0.1")
        assert len(cpes) == 1
        assert cpes[0]["ip"] == "1.1.1.1"

    def test_upsert_updates(self, mock_db):
        db.upsert_cpe("10.0.0.1", {"ip": "1.1.1.1", "signal_health": "green"})
        original_id = db.get_cpes_for_ap("10.0.0.1")[0]["id"]
        db.upsert_cpe("10.0.0.1", {"ip": "1.1.1.1", "signal_health": "red"})
        cpes = db.get_cpes_for_ap("10.0.0.1")
        assert len(cpes) == 1
        assert cpes[0]["signal_health"] == "red"
        assert cpes[0]["id"] == original_id

    @pytest.mark.parametrize("missing_mac", [None, "", "invalid"])
    def test_upsert_fills_missing_mac(self, mock_db, missing_mac):
        db.upsert_cpe("10.0.0.1", {"ip": "192.0.2.50", "mac": missing_mac})
        original_id = db.get_cpes_for_ap("10.0.0.1")[0]["id"]

        db.upsert_cpe("10.0.0.1", {
            "ip": "192.0.2.50", "mac": "00:11:22:33:44:55", "system_name": "updated",
        })

        rows = db.get_cpes_for_ap("10.0.0.1")
        assert len(rows) == 1
        assert rows[0]["id"] == original_id
        assert rows[0]["mac"] == "00:11:22:33:44:55"
        assert rows[0]["system_name"] == "updated"

    @pytest.mark.parametrize("missing_mac", [None, "", "invalid"])
    def test_upsert_keeps_known_mac_through_missing_observation(self, mock_db, missing_mac):
        mac = "00:11:22:33:44:55"
        db.upsert_cpe("10.0.0.1", {"ip": "192.0.2.50", "mac": mac})
        original_id = db.get_cpes_for_ap("10.0.0.1")[0]["id"]

        db.upsert_cpe("10.0.0.1", {
            "ip": "192.0.2.50", "mac": missing_mac, "system_name": "intermediate",
        })
        intermediate = db.get_cpes_for_ap("10.0.0.1")[0]
        assert intermediate["mac"] == mac
        assert intermediate["system_name"] == "intermediate"
        db.upsert_cpe("10.0.0.1", {
            "ip": "192.0.2.50", "mac": mac, "system_name": "latest",
        })

        rows = db.get_cpes_for_ap("10.0.0.1")
        assert len(rows) == 1
        assert rows[0]["id"] == original_id
        assert rows[0]["mac"] == mac
        assert rows[0]["system_name"] == "latest"

    def test_upsert_holds_conflicting_mac_and_continues_poll_writes(self, mock_db, caplog):
        db.upsert_cpe("10.0.0.1", {
            "ip": "192.0.2.50", "mac": "00:11:22:33:44:55", "system_name": "original",
        })
        before = db.get_cpes_for_ap("10.0.0.1")[0]
        peers = [
            {"ip": "192.0.2.50", "mac": "00:11:22:33:44:66", "system_name": "conflict"},
            {"ip": "192.0.2.51", "mac": "00:11:22:33:44:77", "system_name": "next peer"},
        ]

        with caplog.at_level("WARNING", logger=db.__name__):
            for peer in peers:
                db.upsert_cpe("10.0.0.1", peer)

        rows = db.get_cpes_for_ap("10.0.0.1")
        assert len(rows) == 2
        assert rows[0] == before
        assert rows[1]["system_name"] == "next peer"
        assert f"Held CPE cache row {before['id']}: conflicting radio MAC" in caplog.text

    def test_upsert_preserves_observations_when_parent_changes(self, mock_db):
        mac = "00:11:22:33:44:55"
        db.upsert_cpe("10.0.0.1", {"ip": "192.0.2.50", "mac": mac, "system_name": "old"})
        db.upsert_cpe("10.0.0.2", {"ip": "192.0.2.50", "mac": mac, "system_name": "new"})

        rows = mock_db.execute("SELECT ap_ip,ip,system_name FROM cpe_cache").fetchall()
        assert [tuple(row) for row in rows] == [
            ("10.0.0.1", "192.0.2.50", "old"),
            ("10.0.0.2", "192.0.2.50", "new"),
        ]

    def test_upsert_preserves_distinct_hardware_that_reuses_an_ip(self, mock_db):
        db.upsert_cpe("10.0.0.1", {
            "ip": "192.0.2.50", "mac": "00:11:22:33:44:55", "system_name": "first",
        })
        db.upsert_cpe("10.0.0.2", {
            "ip": "192.0.2.50", "mac": "00:11:22:33:44:66", "system_name": "second",
        })

        rows = mock_db.execute(
            "SELECT ap_ip,ip,mac,system_name FROM cpe_cache ORDER BY ap_ip"
        ).fetchall()
        assert [tuple(row) for row in rows] == [
            ("10.0.0.1", "192.0.2.50", "00:11:22:33:44:55", "first"),
            ("10.0.0.2", "192.0.2.50", "00:11:22:33:44:66", "second"),
        ]

    def test_upsert_updates_only_its_key_with_matching_mac_elsewhere(self, mock_db):
        db.upsert_cpe("10.0.0.1", {
            "ip": "192.0.2.50", "mac": "00:11:22:33:44:55", "system_name": "old",
        })
        mock_db.execute(
            "INSERT INTO cpe_cache(ap_ip,ip,mac,system_name) VALUES (?,?,?,?)",
            ("10.0.0.2", "192.0.2.50", "00-11-22-33-44-55", "duplicate"),
        )
        mock_db.commit()

        db.upsert_cpe("10.0.0.2", {
            "ip": "192.0.2.50", "mac": "001122334455", "system_name": "latest",
        })

        rows = mock_db.execute("SELECT ap_ip,ip,mac,system_name FROM cpe_cache").fetchall()
        assert [tuple(row) for row in rows] == [
            ("10.0.0.1", "192.0.2.50", "00:11:22:33:44:55", "old"),
            ("10.0.0.2", "192.0.2.50", "001122334455", "latest"),
        ]

    def test_clear(self, mock_db):
        db.upsert_cpe("10.0.0.1", {"ip": "1.1.1.1", "signal_health": "green"})
        db.clear_cpes_for_ap("10.0.0.1")
        assert len(db.get_cpes_for_ap("10.0.0.1")) == 0

    def test_prune_stale_drops_unlisted(self, mock_db):
        db.upsert_cpe("10.0.0.1", {"ip": "1.1.1.1"})
        db.upsert_cpe("10.0.0.1", {"ip": "1.1.1.2"})
        db.upsert_cpe("10.0.0.1", {"ip": "1.1.1.3"})
        n = db.prune_stale_cpes("10.0.0.1", ["1.1.1.1", "1.1.1.3"])
        ips = {c["ip"] for c in db.get_cpes_for_ap("10.0.0.1")}
        assert n == 1
        assert ips == {"1.1.1.1", "1.1.1.3"}

    def test_prune_empty_list_clears_all(self, mock_db):
        db.upsert_cpe("10.0.0.1", {"ip": "1.1.1.1"})
        db.upsert_cpe("10.0.0.1", {"ip": "1.1.1.2"})
        n = db.prune_stale_cpes("10.0.0.1", [])
        assert n == 2
        assert len(db.get_cpes_for_ap("10.0.0.1")) == 0

    def test_prune_preserves_poll_outcome_for_remaining(self, mock_db):
        """The whole point of prune-vs-clear: poll outcome columns survive
        a re-sync as long as the CPE is still attached."""
        db.upsert_cpe("10.0.0.1", {"ip": "1.1.1.1"})
        db.update_device_config_poll_status("1.1.1.1", "ok", None)
        db.upsert_cpe("10.0.0.1", {"ip": "1.1.1.1", "signal_health": "green"})
        db.prune_stale_cpes("10.0.0.1", ["1.1.1.1"])
        row = mock_db.execute(
            "SELECT last_config_poll_status, last_config_poll_at "
            "FROM cpe_cache WHERE ip = '1.1.1.1'"
        ).fetchone()
        assert row["last_config_poll_status"] == "ok"
        assert row["last_config_poll_at"] is not None

    def test_relocation_reuses_matching_new_cache_row_and_keeps_fresh_telemetry(self, mock_db):
        db.upsert_cpe("10.0.0.1", {
            "ip": "192.0.2.10", "mac": "00:11:22:33:44:55",
            "signal_health": "red", "rx_power": -90,
        })
        db.upsert_cpe("10.0.0.2", {
            "ip": "192.0.2.20", "mac": "00-11-22-33-44-55",
            "signal_health": "green", "rx_power": -55,
        })
        fresh = mock_db.execute(
            "SELECT id FROM cpe_cache WHERE ap_ip = '10.0.0.2' AND ip = '192.0.2.20'"
        ).fetchone()["id"]

        assert db.relocate_cpe_cache(
            "10.0.0.1", "192.0.2.10", "10.0.0.2", "192.0.2.20",
            "001122334455",
        ) is True

        rows = mock_db.execute("SELECT * FROM cpe_cache").fetchall()
        assert len(rows) == 1
        assert rows[0]["id"] == fresh
        assert (rows[0]["ap_ip"], rows[0]["ip"]) == ("10.0.0.2", "192.0.2.20")
        assert (rows[0]["signal_health"], rows[0]["rx_power"]) == ("green", -55)

    def test_relocation_moves_source_when_ip_stays_the_same(self, mock_db):
        db.upsert_cpe("10.0.0.1", {
            "ip": "192.0.2.10", "mac": "00:11:22:33:44:55", "signal_health": "green",
        })

        assert db.relocate_cpe_cache(
            "10.0.0.1", "192.0.2.10", "10.0.0.2", "192.0.2.10",
            "00:11:22:33:44:55",
        ) is True

        row = mock_db.execute("SELECT ap_ip, ip FROM cpe_cache").fetchone()
        assert tuple(row) == ("10.0.0.2", "192.0.2.10")

    def test_relocation_keeps_matching_fresh_row_when_ip_stays_the_same(self, mock_db):
        db.upsert_cpe("10.0.0.1", {
            "ip": "192.0.2.10", "mac": "00:11:22:33:44:55", "signal_health": "red",
        })
        db.upsert_cpe("10.0.0.2", {
            "ip": "192.0.2.10", "mac": "00-11-22-33-44-55",
            "signal_health": "green", "rx_power": -55,
        })
        fresh = mock_db.execute(
            "SELECT id FROM cpe_cache WHERE ap_ip = '10.0.0.2' AND ip = '192.0.2.10'"
        ).fetchone()["id"]

        assert db.relocate_cpe_cache(
            "10.0.0.1", "192.0.2.10", "10.0.0.2", "192.0.2.10",
            "00:11:22:33:44:55",
        ) is True

        rows = mock_db.execute("SELECT * FROM cpe_cache").fetchall()
        assert len(rows) == 1
        assert rows[0]["id"] == fresh
        assert (rows[0]["ap_ip"], rows[0]["ip"]) == ("10.0.0.2", "192.0.2.10")
        assert (rows[0]["signal_health"], rows[0]["rx_power"]) == ("green", -55)

    def test_relocation_destination_only_is_idempotent_when_ip_stays_the_same(self, mock_db):
        db.upsert_cpe("10.0.0.2", {
            "ip": "192.0.2.10", "mac": "00:11:22:33:44:55", "signal_health": "green",
        })

        assert db.relocate_cpe_cache(
            "10.0.0.1", "192.0.2.10", "10.0.0.2", "192.0.2.10",
            "00:11:22:33:44:55",
        ) is True

        row = mock_db.execute("SELECT ap_ip, ip, signal_health FROM cpe_cache").fetchone()
        assert tuple(row) == ("10.0.0.2", "192.0.2.10", "green")

    def test_relocation_rejects_unrelated_destination_owner_without_changes(self, mock_db):
        db.upsert_cpe("10.0.0.1", {
            "ip": "192.0.2.10", "mac": "00:11:22:33:44:55", "signal_health": "red",
        })
        db.upsert_cpe("10.0.0.9", {
            "ip": "192.0.2.20", "mac": "00:11:22:33:44:99", "signal_health": "green",
        })
        before = [tuple(row) for row in mock_db.execute(
            "SELECT ap_ip, ip, mac, signal_health FROM cpe_cache ORDER BY ap_ip"
        )]

        with pytest.raises(ValueError, match="destination ownership"):
            db.relocate_cpe_cache(
                "10.0.0.1", "192.0.2.10", "10.0.0.2", "192.0.2.20",
                "00:11:22:33:44:55",
            )

        after = [tuple(row) for row in mock_db.execute(
            "SELECT ap_ip, ip, mac, signal_health FROM cpe_cache ORDER BY ap_ip"
        )]
        assert after == before

    def test_relocation_rejects_configured_device_at_destination(self, mock_db):
        db.upsert_cpe("10.0.0.1", {"ip": "192.0.2.10", "mac": "00:11:22:33:44:55"})
        db.upsert_access_point("192.0.2.20", "root", "pass")

        with pytest.raises(ValueError, match="configured device"):
            db.relocate_cpe_cache(
                "10.0.0.1", "192.0.2.10", "10.0.0.2", "192.0.2.20",
                "00:11:22:33:44:55",
            )

        row = mock_db.execute("SELECT ap_ip, ip FROM cpe_cache").fetchone()
        assert tuple(row) == ("10.0.0.1", "192.0.2.10")

    def test_relocation_rejects_ambiguous_source_ownership(self, mock_db):
        db.upsert_cpe("10.0.0.1", {"ip": "192.0.2.10", "mac": "00:11:22:33:44:55"})
        # Separate observations of one MAC do not prove device identity.
        mock_db.execute(
            "INSERT INTO cpe_cache(ap_ip,ip,mac) VALUES (?,?,?)",
            ("10.0.0.9", "192.0.2.10", "00:11:22:33:44:55"),
        )
        mock_db.commit()

        with pytest.raises(ValueError, match="source ownership"):
            db.relocate_cpe_cache(
                "10.0.0.1", "192.0.2.10", "10.0.0.2", "192.0.2.20",
                "00:11:22:33:44:55",
            )

        assert mock_db.execute("SELECT COUNT(*) FROM cpe_cache").fetchone()[0] == 2

    def test_relocation_destination_only_matching_row_is_idempotent(self, mock_db):
        db.upsert_cpe("10.0.0.2", {
            "ip": "192.0.2.20", "mac": "00:11:22:33:44:55", "signal_health": "green",
        })

        assert db.relocate_cpe_cache(
            "10.0.0.1", "192.0.2.10", "10.0.0.2", "192.0.2.20",
            "00:11:22:33:44:55",
        ) is True
        row = mock_db.execute("SELECT ap_ip, ip, signal_health FROM cpe_cache").fetchone()
        assert tuple(row) == ("10.0.0.2", "192.0.2.20", "green")

    def test_relocation_rolls_back_and_keeps_source_after_write_failure(self, mock_db):
        db.upsert_cpe("10.0.0.1", {
            "ip": "192.0.2.10", "mac": "00:11:22:33:44:55", "signal_health": "green",
        })
        mock_db.execute("""
            CREATE TRIGGER reject_cpe_relocation
            BEFORE UPDATE OF ap_ip, ip ON cpe_cache
            BEGIN SELECT RAISE(ABORT, 'blocked cache update'); END
        """)
        mock_db.commit()

        with pytest.raises(Exception, match="blocked cache update"):
            db.relocate_cpe_cache(
                "10.0.0.1", "192.0.2.10", "10.0.0.2", "192.0.2.20",
                "00:11:22:33:44:55",
            )

        rows = mock_db.execute("SELECT ap_ip, ip FROM cpe_cache").fetchall()
        assert [tuple(row) for row in rows] == [("10.0.0.1", "192.0.2.10")]

    def test_relocation_does_not_rekey_historical_rows(self, mock_db):
        old_ip = "192.0.2.10"
        db.upsert_cpe("10.0.0.1", {"ip": old_ip, "mac": "00:11:22:33:44:55"})
        mock_db.execute(
            "INSERT INTO device_update_history (ip, role, status) VALUES (?, 'cpe', 'success')",
            (old_ip,),
        )
        mock_db.execute(
            "INSERT INTO device_configs (ip, config_json, config_hash) VALUES (?, '{}', 'hash-old')",
            (old_ip,),
        )
        mock_db.commit()

        db.relocate_cpe_cache(
            "10.0.0.1", old_ip, "10.0.0.2", "192.0.2.20", "00:11:22:33:44:55",
        )

        history = mock_db.execute("SELECT ip FROM device_update_history").fetchall()
        configs = mock_db.execute("SELECT ip, config_hash FROM device_configs").fetchall()
        assert [row["ip"] for row in history] == [old_ip]
        assert [tuple(row) for row in configs] == [(old_ip, "hash-old")]


@pytest.mark.parametrize("failure", [
    "missing_serial", "mismatched_serial", "legacy_uid", "wrong_id", "different_mac",
    "disappeared_owner", "open_conflict", "ap_owner",
])
def test_cpe_relocation_configured_destination_refusals_are_atomic(mock_db, failure):
    old_ap, old_ip, new_ap, new_ip = "10.0.0.1", "192.0.2.10", "10.0.0.2", "192.0.2.20"
    db.upsert_cpe(old_ap, {"ip": old_ip, "mac": "00:11:22:33:44:55"})
    owner_id = db.upsert_device(new_ip, "cpe", "root", "encrypted")
    serial = "CPE-SERIAL"
    if failure == "ap_owner":
        mock_db.execute("UPDATE devices SET role='ap' WHERE id=?", (owner_id,))
    elif failure == "legacy_uid":
        mock_db.execute("UPDATE devices SET uid='legacy', uid_source='ip_legacy' WHERE id=?", (owner_id,))
    elif failure == "mismatched_serial":
        mock_db.execute("UPDATE devices SET uid='OTHER', uid_source='serial' WHERE id=?", (owner_id,))
    elif failure == "open_conflict":
        mock_db.execute("UPDATE devices SET uid=?, uid_source='serial' WHERE id=?", (serial, owner_id))
        mock_db.execute("INSERT INTO identity_conflicts(kind,value,device_ids,created_at,updated_at) VALUES('mac','00:11:22:33:44:55',?,CURRENT_TIMESTAMP,CURRENT_TIMESTAMP)", (str([owner_id]),))
    elif failure == "wrong_id":
        mock_db.execute("UPDATE devices SET uid=?, uid_source='serial' WHERE id=?", (serial, owner_id))
    elif failure != "missing_serial":
        mock_db.execute("UPDATE devices SET uid=?, uid_source='serial' WHERE id=?", (serial, owner_id))
    mock_db.commit()
    before = [tuple(row) for row in mock_db.execute("SELECT ap_ip,ip,mac FROM cpe_cache ORDER BY id")]
    proof = (owner_id + 1 if failure == "wrong_id" else owner_id, serial)
    if failure == "missing_serial":
        proof = (owner_id, "")
    if failure == "disappeared_owner":
        mock_db.execute("DELETE FROM devices WHERE id=?", (owner_id,))
        mock_db.commit()
    with pytest.raises(ValueError):
        db.relocate_cpe_cache(old_ap, old_ip, new_ap, new_ip,
                              "00:11:22:33:66" if failure == "different_mac" else "00:11:22:33:44:55",
                              destination_owner=proof)
    assert [tuple(row) for row in mock_db.execute("SELECT ap_ip,ip,mac FROM cpe_cache ORDER BY id")] == before


def test_cpe_relocation_accepts_same_configured_cpe_and_is_idempotent(mock_db):
    db.upsert_cpe("10.0.0.1", {"ip": "192.0.2.10", "mac": "00:11:22:33:44:55"})
    owner_id = db.upsert_device("192.0.2.20", "cpe", "root", "encrypted")
    mock_db.execute("UPDATE devices SET uid='CPE-SERIAL', uid_source='serial' WHERE id=?", (owner_id,))
    mock_db.commit()
    args = ("10.0.0.1", "192.0.2.10", "10.0.0.2", "192.0.2.20", "00:11:22:33:44:55")
    proof = {"destination_owner": (owner_id, "CPE-SERIAL")}
    assert db.relocate_cpe_cache(*args, **proof)
    assert db.relocate_cpe_cache(*args, **proof)
    assert [tuple(row) for row in mock_db.execute("SELECT ap_ip,ip FROM cpe_cache")] == [("10.0.0.2", "192.0.2.20")]


def test_cpe_relocation_preserves_matching_destination_cache_and_rechecks_proof(mock_db):
    db.upsert_cpe("10.0.0.1", {
        "ip": "192.0.2.10", "mac": "00:11:22:33:44:55", "signal_health": "red",
    })
    db.upsert_cpe("10.0.0.2", {
        "ip": "192.0.2.20", "mac": "00-11-22-33-44-55",
        "signal_health": "green", "rx_power": -55,
    })
    owner_id = db.upsert_device("192.0.2.20", "cpe", "root", "encrypted")
    mock_db.execute(
        "UPDATE devices SET uid='CPE-SERIAL', uid_source='serial' WHERE id=?", (owner_id,)
    )
    mock_db.commit()
    args = ("10.0.0.1", "192.0.2.10", "10.0.0.2", "192.0.2.20", "00:11:22:33:44:55")
    proof = {"destination_owner": (owner_id, "CPE-SERIAL")}

    assert db.relocate_cpe_cache(*args, **proof) is True
    assert db.relocate_cpe_cache(*args, **proof) is True
    rows = mock_db.execute("SELECT ap_ip,ip,signal_health,rx_power FROM cpe_cache").fetchall()
    assert [tuple(row) for row in rows] == [("10.0.0.2", "192.0.2.20", "green", -55)]

    mock_db.execute("UPDATE devices SET uid='CHANGED-SERIAL' WHERE id=?", (owner_id,))
    mock_db.commit()
    before = [tuple(row) for row in mock_db.execute(
        "SELECT ap_ip,ip,mac,signal_health,rx_power FROM cpe_cache"
    )]
    with pytest.raises(ValueError):
        db.relocate_cpe_cache(*args, **proof)
    after = [tuple(row) for row in mock_db.execute(
        "SELECT ap_ip,ip,mac,signal_health,rx_power FROM cpe_cache"
    )]
    assert after == before


class TestApAddressRelocation:
    old_ip = "192.0.2.70"
    new_ip = "192.0.2.71"
    serial = "AP-SERIAL-70"

    def _seed_ap(self, mock_db):
        device_id = db.upsert_access_point(self.old_ip, "admin", "encrypted")
        mock_db.execute(
            "UPDATE devices SET uid = ?, uid_source = 'serial' WHERE id = ?",
            (self.serial, device_id),
        )
        mock_db.commit()
        return device_id

    def test_relocation_moves_ap_and_current_references_in_one_transaction(self, mock_db):
        device_id = self._seed_ap(mock_db)
        db.upsert_cpe(self.old_ip, {"ip": "192.0.2.80", "mac": "00:11:22:33:44:55"})
        db.save_active_job("job-1", "running", "[]", "firmware.bin", self.old_ip)
        mock_db.execute(
            "INSERT INTO device_update_history(ip, role, status) VALUES (?, 'ap', 'success')",
            (self.old_ip,),
        )
        mock_db.commit()

        assert db.relocate_ap_address(device_id, self.serial, self.old_ip, self.new_ip)

        device = mock_db.execute(
            "SELECT id, ip, address_generation FROM devices WHERE id = ?", (device_id,)
        ).fetchone()
        assert tuple(device) == (device_id, self.new_ip, 1)
        assert mock_db.execute(
            "SELECT ip FROM access_points WHERE ip = ?", (self.new_ip,)
        ).fetchone()
        assert mock_db.execute(
            "SELECT ap_ip FROM cpe_cache"
        ).fetchone()["ap_ip"] == self.new_ip
        assert mock_db.execute(
            "SELECT in_flight_device_ip FROM active_jobs WHERE job_id = 'job-1'"
        ).fetchone()[0] == self.new_ip
        assert mock_db.execute(
            "SELECT ip FROM device_update_history"
        ).fetchone()[0] == self.old_ip

    def test_relocation_keeps_persisted_crash_recovery_locator_with_new_marker(self, mock_db):
        device_id = self._seed_ap(mock_db)
        payload = {
            "devices": [self.old_ip],
            "order": [self.old_ip],
            "recovery": {
                self.old_ip: {
                    "original_ip": self.old_ip,
                    "ip": self.old_ip,
                    "serial": self.serial,
                },
            },
        }
        db.save_active_job(
            "job-recovery", "running", json.dumps(payload), "firmware.bin", self.old_ip,
        )

        assert db.relocate_ap_address(device_id, self.serial, self.old_ip, self.new_ip)

        active = mock_db.execute(
            "SELECT device_ips_json, in_flight_device_ip FROM active_jobs "
            "WHERE job_id = 'job-recovery'"
        ).fetchone()
        saved_payload = json.loads(active["device_ips_json"])
        locator = saved_payload["recovery"].get(active["in_flight_device_ip"])
        assert active["in_flight_device_ip"] == self.new_ip
        assert saved_payload["devices"] == [self.new_ip]
        assert saved_payload["order"] == [self.new_ip]
        assert locator["original_ip"] == self.new_ip
        assert locator["ip"] == self.new_ip
        assert locator["serial"] == self.serial

    def test_relocation_rejects_taken_ip(self, mock_db):
        device_id = self._seed_ap(mock_db)
        db.upsert_switch(self.new_ip, "admin", "encrypted")

        with pytest.raises(ValueError, match="owned by another device"):
            db.relocate_ap_address(device_id, self.serial, self.old_ip, self.new_ip)
        assert mock_db.execute("SELECT ip FROM devices WHERE id = ?", (device_id,)).fetchone()[0] == self.old_ip

    def test_relocation_rejects_wrong_serial(self, mock_db):
        device_id = self._seed_ap(mock_db)

        with pytest.raises(ValueError, match="source identity"):
            db.relocate_ap_address(device_id, "OTHER-SERIAL", self.old_ip, self.new_ip)
        assert mock_db.execute("SELECT ip FROM devices WHERE id = ?", (device_id,)).fetchone()[0] == self.old_ip

    def test_relocation_rejects_open_serial_conflict(self, mock_db):
        device_id = self._seed_ap(mock_db)
        mock_db.execute(
            "INSERT INTO identity_conflicts(kind, value, device_ids, state, created_at, updated_at) "
            "VALUES ('serial', ?, ?, 'open', 'now', 'now')",
            (self.serial, f"[{device_id},999]"),
        )
        mock_db.commit()

        with pytest.raises(ValueError, match="open identity conflict"):
            db.relocate_ap_address(device_id, self.serial, self.old_ip, self.new_ip)
        assert mock_db.execute("SELECT ip FROM devices WHERE id = ?", (device_id,)).fetchone()[0] == self.old_ip

    def test_relocation_rolls_back_on_child_reference_write_failure(self, mock_db):
        device_id = self._seed_ap(mock_db)
        db.upsert_cpe(self.old_ip, {"ip": "192.0.2.80", "mac": "00:11:22:33:44:55"})
        mock_db.execute("""
            CREATE TRIGGER reject_ap_relocation
            BEFORE UPDATE OF ap_ip ON cpe_cache
            BEGIN SELECT RAISE(ABORT, 'blocked AP cache update'); END
        """)
        mock_db.commit()

        with pytest.raises(Exception, match="blocked AP cache update"):
            db.relocate_ap_address(device_id, self.serial, self.old_ip, self.new_ip)

        assert tuple(mock_db.execute(
            "SELECT ip, address_generation FROM devices WHERE id = ?", (device_id,)
        ).fetchone()) == (self.old_ip, 0)
        assert mock_db.execute("SELECT ip FROM access_points").fetchone()[0] == self.old_ip
        assert mock_db.execute("SELECT ap_ip FROM cpe_cache").fetchone()[0] == self.old_ip


class TestSettings:
    def test_get_default(self, mock_db):
        val = db.get_setting("schedule_enabled")
        assert val == "true"

    def test_get_missing(self, mock_db):
        assert db.get_setting("nonexistent") is None
        assert db.get_setting("nonexistent", "default") == "default"

    def test_set_and_get(self, mock_db):
        db.set_setting("custom_key", "custom_value")
        assert db.get_setting("custom_key") == "custom_value"

    def test_batch_set(self, mock_db):
        db.set_settings({"key1": "val1", "key2": "val2"})
        assert db.get_setting("key1") == "val1"
        assert db.get_setting("key2") == "val2"

    def test_get_all(self, mock_db):
        settings = db.get_all_settings()
        assert "schedule_enabled" in settings
        assert settings["schedule_enabled"] == "true"

    def test_secret_setting_encrypted_at_rest(self, mock_db):
        """SECRET_SETTINGS_KEYS values round-trip cleartext through the public
        API but sit Fernet-wrapped on disk. (#175)"""
        from updater.crypto import is_encrypted
        db.set_setting("snmp_trap_community", "rotated-community-123")
        # Raw row: encrypted
        row = mock_db.execute(
            "SELECT value FROM settings WHERE key = 'snmp_trap_community'"
        ).fetchone()
        assert is_encrypted(row["value"])
        assert "rotated-community-123" not in row["value"]
        # Public API: cleartext
        assert db.get_setting("snmp_trap_community") == "rotated-community-123"

    def test_non_secret_setting_not_encrypted(self, mock_db):
        """Only allowlisted keys are wrapped; everything else stays raw so
        ops can still grep settings during incidents."""
        from updater.crypto import is_encrypted
        db.set_setting("zip_code", "55719")
        row = mock_db.execute(
            "SELECT value FROM settings WHERE key = 'zip_code'"
        ).fetchone()
        assert not is_encrypted(row["value"])
        assert row["value"] == "55719"

    def test_empty_secret_setting_left_alone(self, mock_db):
        """Empty string means 'not configured' and shouldn't be wrapped —
        a Fernet token of `""` would mislead `is_encrypted()` checks
        downstream."""
        db.set_setting("webhook_secret", "")
        row = mock_db.execute(
            "SELECT value FROM settings WHERE key = 'webhook_secret'"
        ).fetchone()
        assert row["value"] == ""
        assert db.get_setting("webhook_secret") == ""

    def test_set_settings_batch_encrypts_secrets(self, mock_db):
        """The bulk `set_settings` helper honours the allowlist too —
        the FastAPI settings-save endpoint goes through this path."""
        from updater.crypto import is_encrypted
        db.set_settings({
            "email_smtp_password": "s3cr3t",
            "zip_code": "55719",
        })
        rows = {
            r["key"]: r["value"]
            for r in mock_db.execute(
                "SELECT key, value FROM settings WHERE key IN ('email_smtp_password', 'zip_code')"
            ).fetchall()
        }
        assert is_encrypted(rows["email_smtp_password"])
        assert not is_encrypted(rows["zip_code"])
        assert db.get_setting("email_smtp_password") == "s3cr3t"
        assert db.get_setting("zip_code") == "55719"

    def test_legacy_plaintext_migrated_idempotently(self, mock_db):
        from updater.database import _migrate_encrypt_settings
        from updater.crypto import is_encrypted
        mock_db.execute(
            "INSERT OR REPLACE INTO settings (key, value) VALUES ('radius_secret', 'legacy-cleartext')"
        )
        mock_db.commit()
        _migrate_encrypt_settings(mock_db)
        mock_db.commit()
        row = mock_db.execute(
            "SELECT value FROM settings WHERE key = 'radius_secret'"
        ).fetchone()
        assert is_encrypted(row["value"])
        first = row["value"]
        # Idempotent — second run leaves the value byte-identical.
        _migrate_encrypt_settings(mock_db)
        mock_db.commit()
        row2 = mock_db.execute(
            "SELECT value FROM settings WHERE key = 'radius_secret'"
        ).fetchone()
        assert row2["value"] == first
        # And the public-API decrypt round-trips.
        db._invalidate_settings_cache()
        assert db.get_setting("radius_secret") == "legacy-cleartext"


class TestHealthSummary:
    def test_summary(self, mock_db):
        db.upsert_cpe("10.0.0.1", {"ip": "1.1.1.1", "signal_health": "green"})
        db.upsert_cpe("10.0.0.1", {"ip": "1.1.1.2", "signal_health": "yellow"})
        db.upsert_cpe("10.0.0.1", {"ip": "1.1.1.3", "signal_health": "red"})
        summary = db.get_health_summary()
        assert summary == {"green": 1, "yellow": 1, "red": 1}


class TestDeviceUpdateHistory:
    def test_save_and_get_by_ip(self, mock_db):
        db.save_device_update_history(
            job_id="job-1", ip="10.0.0.1", role="ap", pass_number=1,
            status="success", old_version="1.0", new_version="1.1",
            model="TNA-30X", error=None, failed_stage=None,
            stages=[{"stage": "connecting", "started_at": "2026-01-01T00:00:00",
                     "completed_at": "2026-01-01T00:00:02", "success": True}],
            duration_seconds=120.5,
            started_at="2026-01-01T00:00:00", completed_at="2026-01-01T00:02:00",
        )
        history, total = db.get_device_update_history(ip="10.0.0.1")
        assert len(history) == 1
        assert total == 1
        assert history[0]["status"] == "success"
        assert history[0]["ip"] == "10.0.0.1"
        assert history[0]["stages"][0]["stage"] == "connecting"
        assert history[0]["model"] == "TNA-30X"

    def test_get_empty(self, mock_db):
        history, total = db.get_device_update_history(ip="10.0.0.99")
        assert history == []
        assert total == 0

    def test_filter_by_status(self, mock_db):
        db.save_device_update_history(
            job_id="job-1", ip="10.0.0.1", role="ap", pass_number=1,
            status="success", old_version="1.0", new_version="1.1",
            model=None, error=None, failed_stage=None, stages=[],
            duration_seconds=60, started_at="2026-01-01T00:00:00",
            completed_at="2026-01-01T00:01:00",
        )
        db.save_device_update_history(
            job_id="job-2", ip="10.0.0.1", role="ap", pass_number=1,
            status="failed", old_version="1.0", new_version=None,
            model=None, error="Reboot timeout", failed_stage="rebooting",
            stages=[], duration_seconds=300,
            started_at="2026-01-02T00:00:00", completed_at="2026-01-02T00:05:00",
        )
        failed, _ = db.get_device_update_history(status="failed")
        assert len(failed) == 1
        assert failed[0]["failed_stage"] == "rebooting"
        success, _ = db.get_device_update_history(status="success")
        assert len(success) == 1

    def test_filter_by_action(self, mock_db):
        db.save_device_update_history(
            job_id="job-1", ip="10.0.0.1", role="ap", pass_number=1,
            status="success", old_version="1.0", new_version="1.1",
            model=None, error=None, failed_stage=None, stages=[],
            duration_seconds=60, started_at="2026-01-01T00:00:00",
            completed_at="2026-01-01T00:01:00", action="firmware_update",
        )
        db.save_device_update_history(
            job_id=None, ip="10.0.0.1", role="ap", pass_number=1,
            status="success", old_version=None, new_version=None,
            model=None, error=None, failed_stage=None, stages=[],
            duration_seconds=5, started_at="2026-01-02T00:00:00",
            completed_at="2026-01-02T00:00:05", action="config_push",
        )
        fw, _ = db.get_device_update_history(action="firmware_update")
        assert len(fw) == 1
        cfg, _ = db.get_device_update_history(action="config_push")
        assert len(cfg) == 1

    def test_ordering_newest_first(self, mock_db):
        db.save_device_update_history(
            job_id="job-old", ip="10.0.0.1", role="ap", pass_number=1,
            status="success", old_version="1.0", new_version="1.1",
            model=None, error=None, failed_stage=None, stages=[],
            duration_seconds=60, started_at="2026-01-01T00:00:00",
            completed_at="2026-01-01T00:01:00",
        )
        db.save_device_update_history(
            job_id="job-new", ip="10.0.0.1", role="ap", pass_number=1,
            status="success", old_version="1.1", new_version="1.2",
            model=None, error=None, failed_stage=None, stages=[],
            duration_seconds=60, started_at="2026-01-02T00:00:00",
            completed_at="2026-01-02T00:01:00",
        )
        history, total = db.get_device_update_history(ip="10.0.0.1")
        assert len(history) == 2
        assert total == 2
        assert history[0]["job_id"] == "job-new"  # newest first

    def test_pagination(self, mock_db):
        for i in range(5):
            db.save_device_update_history(
                job_id=f"job-{i}", ip="10.0.0.1", role="ap", pass_number=1,
                status="success", old_version="1.0", new_version="1.1",
                model=None, error=None, failed_stage=None, stages=[],
                duration_seconds=60,
                started_at=f"2026-01-0{i+1}T00:00:00",
                completed_at=f"2026-01-0{i+1}T00:01:00",
            )
        page1, total = db.get_device_update_history(limit=2, offset=0)
        assert len(page1) == 2
        assert total == 5
        page2, _ = db.get_device_update_history(limit=2, offset=2)
        assert len(page2) == 2
        assert page1[0]["job_id"] != page2[0]["job_id"]

    def test_get_by_job(self, mock_db):
        db.save_device_update_history(
            job_id="job-1", ip="10.0.0.1", role="ap", pass_number=1,
            status="success", old_version="1.0", new_version="1.1",
            model=None, error=None, failed_stage=None, stages=[],
            duration_seconds=60, started_at="2026-01-01T00:00:00",
            completed_at="2026-01-01T00:01:00",
        )
        db.save_device_update_history(
            job_id="job-1", ip="10.0.0.2", role="cpe", pass_number=1,
            status="failed", old_version="1.0", new_version=None,
            model=None, error="Timeout", failed_stage="rebooting",
            stages=[], duration_seconds=300,
            started_at="2026-01-01T00:00:00", completed_at="2026-01-01T00:05:00",
        )
        records = db.get_device_update_history_by_job("job-1")
        assert len(records) == 2

    def test_cleanup(self, mock_db):
        # Dates are relative to now so the test does not age out.
        now = datetime.now()
        old = now - timedelta(days=400)
        recent = now - timedelta(days=1)
        # Old record
        db.save_device_update_history(
            job_id="job-old", ip="10.0.0.1", role="ap", pass_number=1,
            status="success", old_version="1.0", new_version="1.1",
            model=None, error=None, failed_stage=None, stages=[],
            duration_seconds=60, started_at=old.isoformat(),
            completed_at=(old + timedelta(minutes=1)).isoformat(),
        )
        # Recent record
        db.save_device_update_history(
            job_id="job-new", ip="10.0.0.1", role="ap", pass_number=1,
            status="success", old_version="1.1", new_version="1.2",
            model=None, error=None, failed_stage=None, stages=[],
            duration_seconds=60, started_at=recent.isoformat(),
            completed_at=(recent + timedelta(minutes=1)).isoformat(),
        )
        db.cleanup_old_device_update_history(max_age_days=180)
        remaining, _ = db.get_device_update_history()
        assert len(remaining) == 1
        assert remaining[0]["job_id"] == "job-new"

    def test_multi_pass(self, mock_db):
        db.save_device_update_history(
            job_id="job-1", ip="10.0.0.1", role="ap", pass_number=1,
            status="success", old_version="1.0", new_version="1.1",
            model=None, error=None, failed_stage=None, stages=[],
            duration_seconds=60, started_at="2026-01-01T00:00:00",
            completed_at="2026-01-01T00:01:00",
        )
        db.save_device_update_history(
            job_id="job-1", ip="10.0.0.1", role="ap", pass_number=2,
            status="success", old_version="1.1", new_version="1.1",
            model=None, error=None, failed_stage=None, stages=[],
            duration_seconds=60, started_at="2026-01-01T00:02:00",
            completed_at="2026-01-01T00:03:00",
        )
        records = db.get_device_update_history_by_job("job-1")
        assert len(records) == 2
        assert records[0]["pass_number"] == 1
        assert records[1]["pass_number"] == 2


class TestSessions:
    def test_create_and_get(self, mock_db):
        expires = (datetime.now() + timedelta(hours=24)).isoformat()
        db.create_session("sess-1", "admin", "127.0.0.1", expires)
        session = db.get_session("sess-1")
        assert session is not None
        assert session["username"] == "admin"

    def test_get_expired(self, mock_db):
        expires = (datetime.now() - timedelta(hours=1)).isoformat()
        db.create_session("sess-expired", "admin", "127.0.0.1", expires)
        assert db.get_session("sess-expired") is None

    def test_get_nonexistent(self, mock_db):
        assert db.get_session("does-not-exist") is None

    def test_delete(self, mock_db):
        expires = (datetime.now() + timedelta(hours=24)).isoformat()
        db.create_session("sess-del", "admin", "127.0.0.1", expires)
        db.delete_session("sess-del")
        assert db.get_session("sess-del") is None

    def test_cleanup_expired(self, mock_db):
        future = (datetime.now() + timedelta(hours=24)).isoformat()
        past = (datetime.now() - timedelta(hours=1)).isoformat()
        db.create_session("sess-valid", "admin", "127.0.0.1", future)
        db.create_session("sess-old", "admin", "127.0.0.1", past)
        db.cleanup_expired_sessions()
        assert db.get_session("sess-valid") is not None
        # The expired one was cleaned up - verify by direct query
        row = mock_db.execute("SELECT * FROM sessions WHERE session_id = 'sess-old'").fetchone()
        assert row is None


class TestCheckpointDB:
    def test_checkpoint_runs_without_error(self, tmp_path):
        """checkpoint_db should run PRAGMA wal_checkpoint on a real file."""
        db_file = tmp_path / "test.db"
        conn = sqlite3.connect(str(db_file))
        conn.execute("PRAGMA journal_mode=WAL")
        conn.execute("CREATE TABLE t (id INTEGER)")
        conn.execute("INSERT INTO t VALUES (1)")
        conn.commit()
        conn.close()

        with patch.object(db, "DB_PATH", db_file):
            db.checkpoint_db()  # should not raise

        # Verify data is intact
        conn = sqlite3.connect(str(db_file))
        row = conn.execute("SELECT id FROM t").fetchone()
        assert row[0] == 1
        conn.close()

    def test_checkpoint_handles_missing_db(self, tmp_path):
        """checkpoint_db should handle missing database gracefully."""
        missing = tmp_path / "nonexistent.db"
        with patch.object(db, "DB_PATH", missing):
            db.checkpoint_db()  # should log error, not raise

    def test_checkpoint_truncates_wal(self, tmp_path):
        """After checkpoint(TRUNCATE), the WAL file should be empty."""
        db_file = tmp_path / "test.db"
        conn = sqlite3.connect(str(db_file))
        conn.execute("PRAGMA journal_mode=WAL")
        conn.execute("CREATE TABLE t (id INTEGER)")
        conn.commit()

        # Keep a reader connection open to prevent auto-checkpoint on close
        reader = sqlite3.connect(str(db_file))
        reader.execute("PRAGMA journal_mode=WAL")
        reader.execute("SELECT * FROM t")

        # Write data — WAL will accumulate since reader blocks checkpoint
        for i in range(100):
            conn.execute("INSERT INTO t VALUES (?)", (i,))
        conn.commit()
        conn.close()

        wal_file = tmp_path / "test.db-wal"
        assert wal_file.exists()
        assert wal_file.stat().st_size > 0

        # Close reader so checkpoint can proceed
        reader.close()

        with patch.object(db, "DB_PATH", db_file):
            db.checkpoint_db()

        # After TRUNCATE checkpoint, WAL should be empty
        if wal_file.exists():
            assert wal_file.stat().st_size == 0


class TestFirmwareRegistry:
    """register_firmware stores integrity hashes for the pre-flash check."""

    def test_stores_and_reads_sha256(self, mock_db):
        db.register_firmware("fw.bin", source="manual", sha256="abc123")
        assert db.get_firmware_sha256("fw.bin") == "abc123"

    def test_reupload_updates_hash(self, mock_db):
        db.register_firmware("fw.bin", source="manual", sha256="old")
        db.register_firmware("fw.bin", source="manual", sha256="new")
        assert db.get_firmware_sha256("fw.bin") == "new"

    def test_re_register_without_hash_preserves_stored_hash(self, mock_db):
        # The fetcher re-registers auto firmware (no hash) on every 24h cycle.
        # COALESCE must keep that None from erasing the stored hash, or the
        # pre-flash SHA256 check would silently disarm for auto files.
        db.register_firmware("fw.bin", source="auto", sha256="keepme")
        db.register_firmware("fw.bin", source="auto")  # idempotent, no hash
        assert db.get_firmware_sha256("fw.bin") == "keepme"
