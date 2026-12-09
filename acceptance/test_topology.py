import pytest

from .test_inventory import verify_inventory_recovery


def test_topology_shape(admin_client):
    response = admin_client.get("/api/topology")
    assert response.status_code == 200
    data = response.json()
    assert isinstance(data["sites"], list)
    assert data["total_aps"] >= 0
    assert data["total_cpes"] >= 0
    assert data["total_switches"] >= 0
    assert set(data["overall_health"]) >= {"green", "yellow", "red"}


def test_rust_topology_links_cpes_to_their_site_ap(target, admin_client):
    if target.name != "rust":
        pytest.skip("This contract checks the Rust topology API.")

    verify_inventory_recovery(admin_client)
    site = admin_client.post("/api/sites", json={"name": "Topology site"})
    assert site.status_code == 200
    site_id = site.json()["id"]
    fields = {
        "site_id": site_id,
        "vendor": "tachyon",
        "model": "test",
        "username": "synthetic-topology-user",
        "password": "synthetic-topology-password",
    }
    ap = admin_client.post("/api/devices", json={
        **fields, "ip": "192.0.2.31", "role": "ap",
    })
    assert ap.status_code == 200
    ap_id = ap.json()["id"]
    cpe = admin_client.post("/api/devices", json={
        **fields, "ip": "192.0.2.32", "role": "cpe", "parent_device_id": ap_id,
    })
    assert cpe.status_code == 200

    response = admin_client.get("/api/topology")
    assert response.status_code == 200
    topology = response.json()
    assert (topology["total_aps"], topology["total_cpes"]) == (1, 1)
    site, = topology["sites"]
    assert site["id"] == site_id
    parent, = site["aps"]
    assert parent["id"] == ap_id
    child, = parent["cpes"]
    assert (child["id"], child["parent_device_id"]) == (cpe.json()["id"], ap_id)
    assert child["status"] == "unknown"
    assert child["last_seen_at"] is None
    assert fields["username"] not in response.text
    assert fields["password"] not in response.text
