import sqlite3
from contextlib import closing

import pytest

from .auth import complete_setup, login


def test_settings_survive_restart(target, admin_password):
    with target.start() as manager, manager.client() as client:
        complete_setup(client, admin_password)
        login(client, "admin", admin_password)

        seed = client.put("/api/settings", json={
            "temperature_unit": "f",
            "autoupdate_enabled": "false",
        })
        assert seed.status_code == 200
        initial = client.get("/api/settings")
        assert initial.status_code == 200
        assert initial.json()["settings"]["temperature_unit"] == "f"
        assert initial.json()["resolved_temperature_unit"] == "f"

        updates = {"temperature_unit": "c", "timezone": "UTC"}
        saved = client.put("/api/settings", json=updates)
        assert saved.status_code == 200
        assert saved.json()["success"] is True

        current = client.get("/api/settings")
        assert current.status_code == 200
        assert current.json()["resolved_temperature_unit"] == "c"

    with target.start() as manager, manager.client() as client:
        login(client, "admin", admin_password)
        after_restart = client.get("/api/settings")
        assert after_restart.status_code == 200
        settings = after_restart.json()["settings"]
        assert {key: settings[key] for key in updates} == updates


@pytest.mark.known_bug(
    reason="settings accepts unknown time zones and malformed scheduler scopes",
    issue="https://github.com/sixtyops/manager/issues/1128",
    raises=AssertionError,
)
def test_invalid_scheduler_settings_reject_the_patch(admin_client):
    saved = admin_client.put("/api/settings", json={
        "temperature_unit": "f",
        "timezone": "America/Chicago",
        "schedule_scope": "sites",
        "schedule_scope_data": "1, 23",
    })
    assert saved.status_code == 200
    initial = admin_client.get("/api/settings").json()["settings"]

    def assert_rejected(patch, settings):
        response = admin_client.put("/api/settings", json={"temperature_unit": "c", **patch})
        assert response.status_code == 400
        assert admin_client.get("/api/settings").json()["settings"] == settings

    for patch in (
        {"timezone": "America/No_Such_City"},
        {"schedule_scope_data": "1,west"},
        {"schedule_scope_data": "0"},
        {"schedule_scope_data": "9223372036854775808"},
        {"schedule_scope": "aps"},
    ):
        assert_rejected(patch, initial)

    saved = admin_client.put("/api/settings", json={
        "schedule_scope": "aps",
        "schedule_scope_data": "192.0.2.31, 2001:db8::1",
    })
    assert saved.status_code == 200
    current = admin_client.get("/api/settings").json()["settings"]
    assert current["schedule_scope"] == "aps"
    assert current["schedule_scope_data"] == "192.0.2.31, 2001:db8::1"

    assert_rejected({"schedule_scope_data": "192.0.2.31,not-an-ip"}, current)
    assert_rejected({"schedule_scope_data": "192.0.2.31,"}, current)
    assert_rejected({"schedule_scope": "sites"}, current)


@pytest.mark.known_bug(
    reason="Python does not audit settings updates",
    issue="https://github.com/sixtyops/manager/issues/1096",
    raises=AssertionError,
)
def test_settings_webhook_stays_out_of_responses_audit_and_trace(target, manager, admin_client):
    marker = "synthetic-webhook-marker-1135"
    webhook = f"https://hooks.slack.com/services/TEST/TEST/{marker}"
    saved = admin_client.put("/api/settings", json={
        "slack_webhook_url": webhook,
        "temperature_unit": "c",
    })
    assert saved.status_code == 200
    assert marker not in saved.text

    current = admin_client.get("/api/settings")
    assert current.status_code == 200
    assert marker not in current.text
    assert current.json()["settings"]["slack_webhook_url"] == "********"

    if target.name == "python":
        response = admin_client.get("/api/audit-log", params={"action": "settings.update"})
        assert response.status_code == 200
        audit = response.json()["entries"]
        assert audit
    else:
        with closing(sqlite3.connect(manager.db_path)) as database:
            database.row_factory = sqlite3.Row
            audit = [dict(row) for row in database.execute(
                "SELECT * FROM audit_events WHERE action = ?", ("settings.update",)
            )]
        assert len(audit) == 1
        assert audit[0]["target"] == "settings"
        assert audit[0]["actor"] == "admin"
        assert audit[0]["request_id"]

    assert marker not in str(audit)
    trace = (target.work_dir / "manager.log").read_text()
    assert marker not in trace
    assert any(
        "settings.changed" in line and audit[0]["request_id"] in line
        for line in trace.splitlines()
    )
