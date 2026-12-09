import sqlite3

import pytest

from .auth import login


@pytest.mark.known_bug(
    reason="inventory list exposes device credentials",
    issue="https://github.com/sixtyops/manager/issues/1096",
)
def test_inventory_lists_redact_credentials(manager, admin_client):
    credentials = {
        "ap_username": "synthetic-ap-user-7d31",
        "ap_password": "synthetic-ap-password-7d31",
        "cpe_username": "synthetic-cpe-user-8e42",
        "cpe_password": "synthetic-cpe-password-8e42",
    }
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
    credential_values = set(credentials.values())
    credential_keys = {"username", "password", "passwd", "credential", "credentials"}
    for row in [*rows, *cpe_rows]:
        assert credential_values.isdisjoint(str(value) for value in row.values())
        assert credential_keys.isdisjoint(row)


def test_settings_read_and_write(admin_client):
    saved = admin_client.put("/api/settings", json={"temperature_unit": "c"})
    assert saved.status_code == 200
    assert saved.json()["success"] is True

    current = admin_client.get("/api/settings")
    assert current.status_code == 200
    assert current.json()["settings"]["temperature_unit"] == "c"
    assert "resolved_temperature_unit" in current.json()
