"""Black-box config backup behavior through a Tachyon fake."""

import pytest

from .auth import complete_setup, login

ISSUE = "https://github.com/sixtyops/manager/issues/1064"


@pytest.mark.known_bug(
    reason="Python adds a history row when an unchanged config poll should add no version.",
    issue="https://github.com/sixtyops/manager/issues/1097",
)
def test_tachyon_config_poll_creates_version_and_deduplicates(target, admin_password, fake_tachyons):
    device = fake_tachyons[0]
    with target.start(fake_device_ips=(device.ip,)) as manager, manager.client() as client:
        complete_setup(client, admin_password)
        login(client, "admin", admin_password)
        added = client.post("/api/aps", data={
            "ip": device.ip, "username": "admin", "password": "fake-password",
        })
        assert added.status_code == 200

        first = client.post(f"/api/configs/{device.ip}/poll")
        assert first.status_code == 200
        assert first.json()["success"] is True
        assert first.json()["changed"] is True
        first_history = client.get(f"/api/configs/{device.ip}")
        assert first_history.status_code == 200
        assert len(first_history.json()["history"]) == 1
        first_id = first_history.json()["history"][0]["id"]

        second = client.post(f"/api/configs/{device.ip}/poll")
        assert second.status_code == 200
        assert second.json()["success"] is True
        assert second.json()["changed"] is False
        assert second.json()["config_hash"] == first.json()["config_hash"]
        second_history = client.get(f"/api/configs/{device.ip}")
        assert second_history.status_code == 200
        assert len(second_history.json()["history"]) == 1
        assert second_history.json()["history"][0]["id"] == first_id

        latest = client.get(f"/api/configs/{device.ip}/latest")
        assert latest.status_code == 200
        assert latest.json()["config_hash"] == first.json()["config_hash"]
        assert latest.json()["ip"] == device.ip

        wrong_device = client.get(f"/api/configs/127.0.0.2/snapshot/{first_id}")
        assert wrong_device.status_code == 404
        assert wrong_device.json()["detail"] == "Config snapshot not found"

