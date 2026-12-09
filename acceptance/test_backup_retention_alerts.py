"""Acceptance checks for config retention, scrubbing, alerts and restore."""

from .auth import complete_setup, login


def test_config_rollback_refuses_missing_and_foreign_snapshots(target, admin_password, fake_tachyons):
    device = fake_tachyons[0]
    with target.start(fake_device_ips=(device.ip,)) as manager, manager.client() as client:
        complete_setup(client, admin_password)
        login(client, "admin", admin_password)
        added = client.post("/api/aps", data={
            "ip": device.ip, "username": "admin", "password": "fake-password",
        })
        assert added.status_code == 200

        missing = client.post(f"/api/config-push/rollback/{device.ip}")
        assert missing.status_code == 400
        assert missing.json()["detail"] == "No previous config snapshot available for rollback"

        foreign = client.post(f"/api/config-push/rollback/{device.ip}", json={"config_id": 999999})
        assert foreign.status_code == 404
        assert foreign.json()["detail"] == "Config snapshot not found for this device"


