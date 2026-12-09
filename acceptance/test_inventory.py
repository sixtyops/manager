import sqlite3

import pytest

from .auth import login


@pytest.mark.known_bug(
    reason="inventory list exposes device credentials",
    issue="https://github.com/sixtyops/manager/issues/1096",
)
def test_inventory_lists_redact_credentials(target, manager, admin_client):
    credentials = {
        "ap_username": "synthetic-ap-user-7d31",
        "ap_password": "synthetic-ap-password-7d31",
        "cpe_username": "synthetic-cpe-user-8e42",
        "cpe_password": "synthetic-cpe-password-8e42",
    }
    if target.name == "rust":
        verify_inventory_recovery(admin_client)
        site = admin_client.post("/api/sites", json={"name": "Inventory site"})
        assert site.status_code == 200
        device = {"site_id": site.json()["id"], "vendor": "tachyon", "model": "test"}
        ap = admin_client.post("/api/devices", json={
            **device, "ip": "192.0.2.31", "role": "ap",
            "username": credentials["ap_username"], "password": credentials["ap_password"],
        })
        assert ap.status_code == 200
        cpe = admin_client.post("/api/devices", json={
            **device, "ip": "192.0.2.32", "role": "cpe", "parent_device_id": ap.json()["id"],
            "username": credentials["cpe_username"], "password": credentials["cpe_password"],
        })
        assert cpe.status_code == 200
    else:
        with sqlite3.connect(manager.db_path) as database:
            database.execute(
                "INSERT INTO devices (ip, vendor, role, username, password) VALUES (?, ?, ?, ?, ?)",
                ("192.0.2.31", "tachyon", "ap", credentials["ap_username"], credentials["ap_password"]),
            )
            database.execute(
                "INSERT INTO devices (ip, vendor, role, parent_device_id, username, password) "
                "VALUES (?, ?, ?, (SELECT id FROM devices WHERE ip = ?), ?, ?)",
                ("192.0.2.32", "tachyon", "cpe", "192.0.2.31", credentials["cpe_username"], credentials["cpe_password"]),
            )
            database.execute(
                "INSERT INTO cpe_cache (ap_ip, ip, system_name) VALUES (?, ?, ?)",
                ("192.0.2.31", "192.0.2.32", "synthetic-cpe-system"),
            )
    aps = admin_client.get("/api/aps")
    assert aps.status_code == 200
    rows = aps.json()["aps"]
    assert isinstance(rows, list)
    assert any(row["ip"] == "192.0.2.31" for row in rows)

    cpes = admin_client.get("/api/cpes")
    assert cpes.status_code == 200
    cpe_rows = cpes.json()["cpes"]
    assert isinstance(cpe_rows, list)
    assert any(row["ip"] == "192.0.2.32" for row in cpe_rows)
    credential_values = set(credentials.values())
    credential_keys = {"username", "password", "passwd", "credential", "credentials"}
    for row in [*rows, *cpe_rows]:
        assert credential_values.isdisjoint(str(value) for value in row.values())
        assert credential_keys.isdisjoint(row)


def verify_inventory_recovery(client):
    setup = client.post("/api/recovery/setup", json={})
    assert setup.status_code == 201
    verified = client.post(
        "/api/recovery/verify", json={"recovery_key": setup.json()["recovery_key"]}
    )
    assert verified.status_code == 200


def test_rust_inventory_roles_paging_and_atomic_writes(target, manager, admin_client, admin_password):
    if target.name != "rust":
        pytest.skip("This contract checks the Rust inventory transaction and audit schema.")

    for role in ("operator", "viewer"):
        assert admin_client.post("/api/users", json={
            "username": role, "role": role, "password": admin_password,
        }).status_code == 200

    with manager.client() as operator, manager.client() as viewer:
        assert viewer.get("/api/sites").status_code == 401
        login(operator, "operator", admin_password)
        login(viewer, "viewer", admin_password)
        verify_inventory_recovery(admin_client)
        added = operator.post("/api/sites", json={"name": "Inventory site"})
        assert added.status_code == 200
        site_id = added.json()["id"]
        assert viewer.get("/api/sites").json()["sites"][0]["id"] == site_id
        assert viewer.post("/api/sites", json={"name": "Blocked"}).status_code == 403

        fields = {
            "ip": "192.0.2.31", "site_id": site_id,
            "vendor": "tachyon", "model": "test", "role": "ap",
        }
        added = operator.post("/api/devices", json={
            **fields, "username": "test-user", "password": "test-password",
        })
        assert added.status_code == 200
        device_id = added.json()["id"]
        path = f"/api/devices/{device_id}"
        assert viewer.put(path, json=fields).status_code == 403
        assert viewer.delete(path).status_code == 403
        assert viewer.get("/api/aps?limit=501").status_code == 400
        assert viewer.get("/api/aps?offset=-1").status_code == 400
        assert viewer.get("/api/aps?limit=500&offset=1").json()["aps"] == []
        assert viewer.get("/api/switches").json()["switches"] == []

        edited = operator.put(path, json={**fields, "ip": "192.0.2.32"})
        assert edited.status_code == 200
        rows = viewer.get(f"/api/aps?limit=1&site_id={site_id}").json()["aps"]
        assert [(row["id"], row["ip"]) for row in rows] == [(device_id, "192.0.2.32")]
        assert operator.delete(f"/api/sites/{site_id}").status_code == 409

        with sqlite3.connect(manager.db_path) as database:
            database.execute("""
                CREATE TRIGGER fail_inventory_audit BEFORE INSERT ON audit_events
                WHEN NEW.action = 'device.created'
                BEGIN SELECT RAISE(ABORT, 'test audit failure'); END
            """)
        rejected = operator.post("/api/devices", json={
            **fields, "username": "second-user", "password": "second-password",
        })
        assert rejected.status_code == 503
        assert len(viewer.get("/api/aps").json()["aps"]) == 1
        with sqlite3.connect(manager.db_path) as database:
            assert database.execute("SELECT COUNT(*) FROM secret_versions").fetchone() == (1,)
            assert database.execute("""
                SELECT actor, action, target FROM audit_events
                WHERE action IN ('device.created', 'device.updated') ORDER BY id
            """).fetchall() == [
                ("operator", "device.created", str(device_id)),
                ("operator", "device.updated", str(device_id)),
            ]

        assert operator.delete(path).status_code == 200
        assert operator.delete(path).status_code == 200
        assert viewer.get("/api/aps").json()["aps"] == []
        with sqlite3.connect(manager.db_path) as database:
            assert database.execute("""
                SELECT COUNT(*) FROM audit_events WHERE action = 'device.deleted'
            """).fetchone() == (1,)


def test_settings_read_and_write(admin_client):
    saved = admin_client.put("/api/settings", json={"temperature_unit": "c"})
    assert saved.status_code == 200
    assert saved.json()["success"] is True

    current = admin_client.get("/api/settings")
    assert current.status_code == 200
    assert current.json()["settings"]["temperature_unit"] == "c"
    assert "resolved_temperature_unit" in current.json()
