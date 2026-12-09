from .auth import complete_setup, login


def test_polls_fake_tachyon_online_with_firmware(target, admin_password, fake_tachyons):
    ips = tuple(device.ip for device in fake_tachyons)
    with target.start(fake_device_ips=ips) as manager, manager.client() as client:
        complete_setup(client, admin_password)
        login(client, "admin", admin_password)
        for device in fake_tachyons:
            added = client.post("/api/aps", data={
                "ip": device.ip, "username": "admin", "password": "fake-password",
            })
            assert added.status_code == 200

        response = client.get("/api/aps")
        assert response.status_code == 200
        aps = {row["ip"]: row for row in response.json()["aps"]}
        for device in fake_tachyons:
            ap = aps[device.ip]
            assert ap["last_seen"]
            assert not ap["last_error"]
            assert ap["firmware_version"] == device.firmware
