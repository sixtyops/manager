import pytest

from .auth import login


@pytest.mark.known_bug(
    reason="Python v1 does not implement the v2 Rust /api/rogue-dhcp API.",
    issue="https://github.com/sixtyops/manager/issues/1307",
)
def test_rogue_dhcp_incident_api_and_ui(manager, admin_password):
    with manager.client() as admin:
        assert admin.get("/api/rogue-dhcp/incidents").status_code == 401
        response = admin.post("/setup", data={"new_password": admin_password, "confirm_password": admin_password})
        assert response.status_code == 303
        login(admin, "admin", admin_password)
        site_response = admin.post("/api/sites", json={"name": "DHCP test site"})
        assert site_response.status_code == 200
        site_id = site_response.json()["id"]
        setup = admin.post("/api/recovery/setup", json={})
        assert setup.status_code == 201
        verified = admin.post("/api/recovery/verify", json={"recovery_key": setup.json()["recovery_key"]})
        assert verified.status_code == 200
        device_response = admin.post("/api/devices", json={
            "site_id": site_id, "ip": "192.0.2.201", "vendor": "tachyon",
            "model": "TNA-301", "role": "ap", "username": "test", "password": "test",
        })
        assert device_response.status_code == 200
        device_id = device_response.json()["id"]
        assert admin.post("/api/users", json={"username": "operator", "role": "operator", "password": admin_password}).status_code == 200
        with manager.client() as operator:
            login(operator, "operator", admin_password)
            assert operator.get("/api/rogue-dhcp/incidents").status_code == 200
            assert operator.post("/api/rogue-dhcp/evidence", json={}).status_code == 403
        evidence = {"device_id": device_id, "site_id": site_id, "operation_key": "dhcp-episode", "kind": "rogue", "server_ip": "198.51.100.44", "observed_at_ms": 1797070000000}
        assert admin.post("/api/rogue-dhcp/evidence", json={**evidence, "operation_key": "invalid-ip", "server_ip": "not-an-ip"}).status_code == 400
        assert admin.post("/api/rogue-dhcp/evidence", json={**evidence, "device_id": 999999}).status_code == 404
        assert admin.post("/api/rogue-dhcp/evidence", json={**evidence, "site_id": 999999}).status_code == 404
        assert admin.post("/api/rogue-dhcp/evidence", json=evidence).status_code == 201
        retry = admin.post("/api/rogue-dhcp/evidence", json=evidence)
        assert retry.status_code == 200 and retry.json()["deduplicated"]
        clear = {**evidence, "operation_key": "dhcp-clear", "kind": "clear"}
        assert admin.post("/api/rogue-dhcp/evidence", json=clear).status_code == 201
        missing = {**evidence, "operation_key": "dhcp-missing", "kind": "missing"}
        assert admin.post("/api/rogue-dhcp/evidence", json=missing).status_code == 200
        listing = admin.get("/api/rogue-dhcp/incidents?state=all&limit=1")
        assert listing.status_code == 200 and listing.json()["summary"]["detected"] == 0
        assert listing.json()["items"][0]["state"] == "cleared"
        detected = admin.get("/api/rogue-dhcp/incidents?state=detected")
        cleared = admin.get("/api/rogue-dhcp/incidents?state=cleared")
        assert detected.json()["total"] == 0 and detected.json()["summary"]["cleared"] == 1
        assert cleared.json()["total"] == 1 and cleared.json()["next_offset"] is None
        assert admin.get("/api/rogue-dhcp/incidents/dhcp-episode").status_code == 200
        assert admin.get("/api/rogue-dhcp/incidents/missing-key").status_code == 404
        assert admin.get("/api/rogue-dhcp/incidents/" + "x" * 129).status_code == 400
        actions = [row["action"] for row in admin.get("/api/audit").json()["items"]]
        assert "rogue_dhcp.detected" in actions and "rogue_dhcp.cleared" in actions
        page = admin.get("/")
        assert "Rogue DHCP Alerts" in page.text
        assert "script-src 'self'" in page.headers["content-security-policy"]
