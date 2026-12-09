def test_site_crud(admin_client):
    created = admin_client.post("/api/sites", data={
        "name": "Acceptance site", "location": "Loopback lab",
        "latitude": "41.0", "longitude": "-87.0",
    })
    assert created.status_code == 200
    site_id = created.json()["id"]

    listed = admin_client.get("/api/sites")
    assert listed.status_code == 200
    site = next(item for item in listed.json()["sites"] if item["id"] == site_id)
    assert site["name"] == "Acceptance site"

    changed = admin_client.put(f"/api/sites/{site_id}", data={"name": "Updated site"})
    assert changed.status_code == 200
    assert changed.json()["success"] is True

    removed = admin_client.delete(f"/api/sites/{site_id}")
    assert removed.status_code == 200
    assert removed.json()["success"] is True
