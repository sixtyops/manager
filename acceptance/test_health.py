import sqlite3
import time
from contextlib import closing, contextmanager

import pytest


class CachedHealthResponse(AssertionError):
    pass


@contextmanager
def unavailable_database(db_path):
    with closing(sqlite3.connect(f"{db_path.as_uri()}?mode=rw", uri=True, timeout=2)) as db:
        original_sql, = db.execute(
            "SELECT sql FROM sqlite_schema WHERE type = 'table' AND name = 'settings'"
        ).fetchone()
        db.execute("PRAGMA writable_schema = ON")
        _replace_settings_schema(db, "invalid schema")
        try:
            yield
        finally:
            _replace_settings_schema(db, original_sql)


def _replace_settings_schema(db, sql):
    with db:
        db.execute("BEGIN IMMEDIATE")
        version, = db.execute("PRAGMA schema_version").fetchone()
        db.execute("UPDATE sqlite_schema SET sql = ? WHERE type = 'table' AND name = 'settings'", (sql,))
        db.execute(f"PRAGMA schema_version = {version + 1}")


def test_healthy(manager):
    with manager.client() as client:
        response = client.get("/healthz")
    assert response.status_code == 200
    assert response.json() == {"status": "ok", "db": "ok"}


def test_health_turns_degraded_when_database_is_unavailable(manager):
    schema_query = "SELECT count(*) FROM sqlite_schema"
    with manager.client() as client, closing(sqlite3.connect(
        f"{manager.db_path.as_uri()}?mode=ro", uri=True,
    )) as reader:
        assert reader.execute(schema_query).fetchone()[0] > 0
        with unavailable_database(manager.db_path):
            with pytest.raises(sqlite3.DatabaseError, match="malformed database schema"):
                reader.execute(schema_query).fetchone()

            deadline = time.monotonic() + 8
            response = client.get("/healthz")
            while response.status_code == 200 and time.monotonic() < deadline:
                time.sleep(0.1)
                response = client.get("/healthz")
            assert response.status_code == 503
            assert response.json() == {"status": "degraded", "db": "unavailable"}

        assert reader.execute(schema_query).fetchone()[0] > 0
        assert client.get("/healthz").status_code == 200


@pytest.mark.known_bug(
    reason="Python can report a healthy database from the settings cache after storage fails.",
    issue="https://github.com/sixtyops/manager/issues/1104",
    raises=CachedHealthResponse,
)
def test_health_checks_database_on_each_request(target, manager, admin_client):
    with manager.client() as client:
        for _ in range(3):
            started = time.monotonic()
            saved = admin_client.put("/api/settings", json={"temperature_unit": "c"})
            assert saved.status_code == 200
            assert client.get("/healthz").status_code == 200
            with unavailable_database(manager.db_path):
                response = client.get("/healthz")
                sample_age = time.monotonic() - started
            if response.status_code == 200 and response.json().get("db") == "ok":
                raise CachedHealthResponse("Health reported OK after loss of the database.")
            assert response.status_code == 503
            assert response.json() == {"status": "degraded", "db": "unavailable"}
            # A slow run can let Python's five-second cache expire before the request.
            if target.name != "python" or sample_age < 4:
                return
    pytest.fail("Could not sample health within Python's cache lifetime.")
