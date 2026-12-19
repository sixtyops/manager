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


def test_weather_status_requires_authentication_and_reports_missing_zip(target, admin_password):
    with target.start() as manager, manager.client() as client:
        complete_setup(client, admin_password)
        route = "/api/weather/status"
        assert client.get(route).status_code in (401, 403)

        login(client, "admin", admin_password)
        response = client.get(route)
        assert response.status_code == 200
        assert response.json() == {
            "enabled": False,
            "status": "disabled",
            "temp_c": None,
            "temp_f": None,
            "min_temp_c": -4.0,
            "min_temp_f": pytest.approx(24.8),
            "zip_code": None,
            "sampled_at": None,
            "detail": "Weather Guard is disabled.",
        }

        assert client.put("/api/settings", json={
            "weather_check_enabled": True,
            "zip_code": "invalid",
        }).status_code == 200
        response = client.get(route)
        assert response.status_code == 200
        status = response.json()
        assert status["status"] == "stale"
        assert status["enabled"] is True
        assert status["sampled_at"] is None
        assert status["zip_code"] == "invalid"
        assert "ZIP" in status["detail"]


def test_settings_can_return_to_auto_timezone(admin_client):
    for patch in (
        {"timezone": "America/Chicago", "temperature_unit": "c"},
        {"timezone": "auto"},
    ):
        saved = admin_client.put("/api/settings", json=patch)
        assert saved.status_code == 200
        assert saved.json()["success"] is True

        current = admin_client.get("/api/settings")
        assert current.status_code == 200
        assert current.json()["settings"]["timezone"] == patch["timezone"]


class UnknownTimeZoneAccepted(Exception):
    pass


class InvalidSchedulerScopeAccepted(Exception):
    pass


invalid_scope_bug = pytest.mark.known_bug(
    reason="Python saves malformed scheduler scopes",
    issue="https://github.com/sixtyops/manager/issues/1128",
    raises=InvalidSchedulerScopeAccepted,
)


@pytest.mark.parametrize(("scope", "patch"), [
    pytest.param(
        "sites", {"timezone": "America/No_Such_City"}, id="unknown-time-zone",
        marks=pytest.mark.known_bug(
            reason="Python saves unknown time zones",
            issue="https://github.com/sixtyops/manager/issues/1128",
            raises=UnknownTimeZoneAccepted,
        ),
    ),
    pytest.param("sites", {"schedule_scope_data": "1,west"},
                 id="non-numeric-site-id", marks=invalid_scope_bug),
    pytest.param("sites", {"schedule_scope_data": "0"},
                 id="zero-site-id", marks=invalid_scope_bug),
    pytest.param("sites", {"schedule_scope_data": "9223372036854775808"},
                 id="out-of-range-site-id", marks=invalid_scope_bug),
    pytest.param("sites", {"schedule_scope": "aps"},
                 id="site-ids-as-ap-addresses", marks=invalid_scope_bug),
    pytest.param("aps", {"schedule_scope_data": "192.0.2.31,not-an-ip"},
                 id="invalid-ap-address", marks=invalid_scope_bug),
    pytest.param("aps", {"schedule_scope_data": "192.0.2.31,"},
                 id="missing-ap-address", marks=invalid_scope_bug),
    pytest.param("aps", {"schedule_scope": "sites"},
                 id="ap-addresses-as-site-ids", marks=invalid_scope_bug),
])
def test_invalid_scheduler_settings_reject_the_patch(admin_client, scope, patch):
    seed = {
        "temperature_unit": "f",
        "timezone": "America/Chicago",
        "schedule_scope": scope,
        "schedule_scope_data": "1, 23" if scope == "sites" else "192.0.2.31, 2001:db8::1",
    }
    saved = admin_client.put("/api/settings", json=seed)
    assert saved.status_code == 200
    assert saved.json()["success"] is True
    before = admin_client.get("/api/settings")
    assert before.status_code == 200
    initial = before.json()["settings"]
    assert {key: initial[key] for key in seed} == seed

    updates = {"temperature_unit": "c", **patch}
    response = admin_client.put("/api/settings", json=updates)
    after = admin_client.get("/api/settings")
    assert after.status_code == 200
    current = after.json()["settings"]
    if response.status_code == 200:
        assert response.json()["success"] is True
        assert current == (initial | updates)
        if "timezone" in patch:
            raise UnknownTimeZoneAccepted("Manager saved an unknown time zone.")
        raise InvalidSchedulerScopeAccepted("Manager saved an invalid scheduler scope.")

    assert response.status_code == 400
    assert current == initial


def test_settings_webhook_stays_out_of_responses(admin_client):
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
