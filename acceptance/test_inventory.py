from .auth import login


def test_inventory_lists_redact_credentials(manager, admin_client):
    aps = admin_client.get("/api/aps")
    assert aps.status_code == 200
    rows = aps.json()["aps"]
    assert isinstance(rows, list)
    assert all("password" not in row for row in rows)

    cpes = admin_client.get("/api/cpes")
    assert cpes.status_code == 200
    assert isinstance(cpes.json()["cpes"], list)


def test_settings_read_and_write(admin_client):
    saved = admin_client.put("/api/settings", json={"temperature_unit": "c"})
    assert saved.status_code == 200
    assert saved.json()["success"] is True

    current = admin_client.get("/api/settings")
    assert current.status_code == 200
    assert current.json()["settings"]["temperature_unit"] == "c"
    assert "resolved_temperature_unit" in current.json()
