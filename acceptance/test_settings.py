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
