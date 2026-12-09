def test_settings_change_is_audited(admin_client):
    created = admin_client.post("/api/users", json={
        "username": "audit-fixture", "password": "audit-fixture-password",
        "role": "viewer",
    })
    assert created.status_code == 200

    response = admin_client.get("/api/audit-log", params={"action": "user.create"})
    assert response.status_code == 200
    data = response.json()
    assert data["total"] >= 1
    assert any(entry["action"] == "user.create" for entry in data["entries"])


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
