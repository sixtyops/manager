import time

from .auth import complete_setup, login


def test_polls_fake_tachyon_online_with_firmware(target, admin_password, fake_tachyons):
    ips = tuple(device.ip for device in fake_tachyons)
    with target.start(fake_device_ips=ips) as manager, manager.client() as client:
        complete_setup(client, admin_password)
        login(client, "admin", admin_password)
        rust_target = __import__("os").environ.get("ACCEPTANCE_TARGET") == "rust"
        site_id = None
        if rust_target:
            recovery = client.post("/api/recovery/setup", json={})
            assert recovery.status_code == 201
            verified = client.post("/api/recovery/verify", json={
                "recovery_key": recovery.json()["recovery_key"],
            })
            assert verified.status_code == 200
            site_id = client.post("/api/sites", json={"name": "Fake Tachyon acceptance"}).json()["id"]
        for device in fake_tachyons:
            fields = {"ip": device.ip, "username": "admin", "password": "fake-password"}
            if rust_target:
                fields.update(site_id=site_id, vendor="tachyon", model="TNA-301", role="ap")
            added = client.post("/api/aps", data=fields)
            assert added.status_code == 200
            if rust_target:
                approval_path = f"/api/devices/{added.json()['id']}/pin-approval"
                deadline = time.monotonic() + 10
                while True:
                    approved = client.post(approval_path, json={"fingerprint": device.fingerprint})
                    if approved.status_code == 204:
                        break
                    assert approved.status_code == 409
                    assert time.monotonic() < deadline, approved.text
                    time.sleep(0.1)

        deadline = time.monotonic() + 30
        while True:
            response = client.get("/api/aps")
            assert response.status_code == 200
            aps = {row["ip"]: row for row in response.json()["aps"]}
            if all(aps[device.ip].get("last_seen") for device in fake_tachyons):
                break
            assert time.monotonic() < deadline, response.json()
            time.sleep(0.1)
        for device in fake_tachyons:
            ap = aps[device.ip]
            assert ap["last_seen"]
            assert not ap["last_error"]
            assert ap["firmware_version"] == device.firmware
