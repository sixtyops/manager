import json

import pytest

from .auth import login


class InventoryCredentialLeak(AssertionError):
    pass


@pytest.mark.known_bug(
    reason="inventory list exposes device credentials",
    issue="https://github.com/sixtyops/manager/issues/1096",
    raises=InventoryCredentialLeak,
)
def test_inventory_lists_redact_credentials(target, manager, admin_client):
    credentials = {
        "ap_username": "synthetic-ap-user-7d31",
        "ap_password": "synthetic-ap-password-7d31",
        "cpe_username": "synthetic-cpe-user-8e42",
        "cpe_password": "synthetic-cpe-password-8e42",
    }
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
    aps = admin_client.get("/api/aps")
    assert aps.status_code == 200
    ap_payload = aps.json()
    rows = ap_payload["aps"]
    assert isinstance(rows, list)
    assert any(row["ip"] == "192.0.2.31" for row in rows)

    cpes = admin_client.get("/api/cpes")
    assert cpes.status_code == 200
    cpe_payload = cpes.json()
    cpe_rows = cpe_payload["cpes"]
    assert isinstance(cpe_rows, list)
    assert any(row["ip"] == "192.0.2.32" for row in cpe_rows)
    response_bodies = (aps.text, cpes.text, json.dumps([ap_payload, cpe_payload]))
    credential_keys = {"username", "password", "passwd", "credential", "credentials"}
    if any(value in body for body in response_bodies for value in credentials.values()) or any(
        not credential_keys.isdisjoint(row) for row in [*rows, *cpe_rows]
    ):
        raise InventoryCredentialLeak("Inventory response exposed device credentials.")


def verify_inventory_recovery(client):
    setup = client.post("/api/recovery/setup", json={})
    assert setup.status_code == 201
    verified = client.post(
        "/api/recovery/verify", json={"recovery_key": setup.json()["recovery_key"]}
    )
    assert verified.status_code == 200


def test_rust_inventory_roles_paging_and_atomic_writes(target, manager, admin_client, admin_password):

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
        credentials = {"username": "test-user", "password": "test-password"}
        assert operator.post("/api/devices", json={**fields, **credentials}).status_code == 403
        added = admin_client.post("/api/devices", json={**fields, **credentials})
        assert added.status_code == 200
        device_id = added.json()["id"]
        path = f"/api/devices/{device_id}"
        for base, key in [(path, "aps"), (f"/api/sites/{site_id}", "sites")]:
            snooze = base + "/firmware-snooze"
            foreign = {"Origin": "https://other.example"}
            assert admin_client.post(snooze, headers=foreign, json={"days": 7}).status_code == 403
            assert operator.post(snooze, json={"days": 7}).status_code == 403
            assert admin_client.post(snooze, json={"days": 30}).status_code == 204
            assert admin_client.delete(snooze, headers=foreign).status_code == 403
            assert viewer.delete(snooze).status_code == 403
            assert viewer.get(f"/api/{key}").json()[key][0]["snooze_until"] > 0
            assert admin_client.delete(snooze).status_code == 204
            assert "snooze_until" not in viewer.get(f"/api/{key}").json()[key][0]
        assert viewer.put(path, json=fields).status_code == 403
        assert viewer.delete(path).status_code == 403
        assert operator.delete(path).status_code == 403
        assert operator.put(path, json={**fields, **credentials}).status_code == 403
        assert viewer.get("/api/aps?limit=501").status_code == 400
        assert viewer.get("/api/aps?offset=-1").status_code == 400
        assert viewer.get("/api/aps?limit=500&offset=1").json()["aps"] == []
        assert viewer.get("/api/switches").json()["switches"] == []

        assert operator.put(path, json={**fields, "model": "updated"}).status_code == 200
        readdress = {**fields, "ip": "192.0.2.32"}
        assert operator.put(path, json=readdress).status_code == 403
        assert viewer.get("/api/aps").json()["aps"][0]["ip"] == fields["ip"]
        edited = admin_client.put(path, json=readdress)
        assert edited.status_code == 200
        rows = viewer.get(f"/api/aps?limit=1&site_id={site_id}").json()["aps"]
        assert [(row["id"], row["ip"]) for row in rows] == [(device_id, "192.0.2.32")]
        assert operator.delete(f"/api/sites/{site_id}").status_code == 409

        assert admin_client.delete(path).status_code == 200
        assert admin_client.delete(path).status_code == 200
        assert viewer.get("/api/aps").json()["aps"] == []

        ids = []
        for host in range(1, 102):
            added = admin_client.post("/api/devices", json={
                **fields, "ip": f"192.0.2.{host}",
                "username": "test-user", "password": "test-password",
            })
            assert added.status_code == 200
            ids.append(added.json()["id"])

        first_page = viewer.get("/api/aps")
        next_page = viewer.get("/api/aps?offset=100")
        assert first_page.status_code == next_page.status_code == 200
        assert len(set(ids)) == 101
        assert [row["id"] for row in first_page.json()["aps"]] == ids[:100]
        assert [row["id"] for row in next_page.json()["aps"]] == ids[100:]


def test_settings_read_and_write(admin_client):
    saved = admin_client.put("/api/settings", json={"temperature_unit": "c"})
    assert saved.status_code == 200
    assert saved.json()["success"] is True

    current = admin_client.get("/api/settings")
    assert current.status_code == 200
    assert current.json()["settings"]["temperature_unit"] == "c"
    assert "resolved_temperature_unit" in current.json()
