import pytest


@pytest.mark.known_bug(
    reason="settings update not audited",
    issue="https://github.com/sixtyops/manager/issues/1096",
)
def test_settings_change_is_audited(admin_client):
    changed = admin_client.put("/api/settings", json={"temperature_unit": "c"})
    assert changed.status_code == 200

    response = admin_client.get("/api/audit-log", params={"action": "settings.update"})
    assert response.status_code == 200
    data = response.json()
    assert data["total"] >= 1
    entry = next(entry for entry in data["entries"] if entry["action"] == "settings.update")
    assert entry["target_type"] == "settings"
    assert entry["username"] == "admin"


def test_audit_log_requires_admin(manager, admin_password):
    from .auth import complete_setup, login

    with manager.client() as admin:
        complete_setup(admin, admin_password)
        login(admin, "admin", admin_password)
        password = "operator-password-fixture"
        created = admin.post("/api/users", json={
            "username": "operator", "password": password, "role": "operator",
        })
        assert created.status_code == 200

    with manager.client() as operator:
        login(operator, "operator", password)
        assert operator.get("/api/audit-log").status_code == 403
