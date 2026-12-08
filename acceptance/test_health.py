import time
from contextlib import contextmanager

import pytest


class CachedHealthResponse(AssertionError):
    pass


@contextmanager
def unavailable_database(db_path):
    original = db_path.with_suffix(".saved")
    db_path.rename(original)
    try:
        db_path.mkdir()
        try:
            yield
        finally:
            db_path.rmdir()
    finally:
        original.rename(db_path)


def test_healthy(manager):
    with manager.client() as client:
        response = client.get("/healthz")
    assert response.status_code == 200
    assert response.json() == {"status": "ok", "db": "ok"}


def test_health_turns_degraded_when_database_is_unavailable(manager):
    with manager.client() as client, unavailable_database(manager.db_path):
        deadline = time.monotonic() + 8
        response = client.get("/healthz")
        while response.status_code == 200 and time.monotonic() < deadline:
            time.sleep(0.1)
            response = client.get("/healthz")
        assert response.status_code == 503
        assert response.json() == {"status": "degraded", "db": "unavailable"}

    with manager.client() as client:
        assert client.get("/healthz").status_code == 200


@pytest.mark.known_bug(
    reason="Python can report a healthy database from the settings cache after storage fails.",
    issue="https://github.com/sixtyops/manager/issues/1094",
    raises=CachedHealthResponse,
)
def test_health_checks_database_on_each_request(manager, admin_client):
    saved = admin_client.put("/api/settings", json={"temperature_unit": "c"})
    assert saved.status_code == 200
    with manager.client() as client:
        assert client.get("/healthz").status_code == 200
        with unavailable_database(manager.db_path):
            response = client.get("/healthz")
        if response.status_code == 200 and response.json().get("db") == "ok":
            raise CachedHealthResponse("Health reported OK after loss of the database.")
    assert response.status_code == 503
    assert response.json() == {"status": "degraded", "db": "unavailable"}
