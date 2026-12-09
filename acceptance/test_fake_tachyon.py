import hashlib
import ssl
import time

from .auth import complete_setup, login
from .test_inventory import verify_inventory_recovery


def test_polls_fake_tachyon_online_with_firmware(target, admin_password, fake_tachyons):
    ips = tuple(device.ip for device in fake_tachyons)
    with target.start(fake_device_ips=ips) as manager, manager.client() as client:
        complete_setup(client, admin_password)
        login(client, "admin", admin_password)
        if target.name == "rust":
            verify_inventory_recovery(client)
            site = client.post("/api/sites", json={"name": "Fake AP site"})
            assert site.status_code == 200
            site_id = site.json()["id"]

        for index, device in enumerate(fake_tachyons):
            fields = {"ip": device.ip, "username": "admin", "password": "fake-password"}
            if target.name == "rust":
                certificate = ssl.get_server_certificate((device.ip, 443), timeout=3)
                fingerprint = hashlib.sha256(ssl.PEM_cert_to_DER_cert(certificate)).hexdigest()
                fields.update(site_id=site_id, model=device.model)
                if index == 0:
                    fields["fingerprint"] = fingerprint
                added = client.post("/api/aps", json=fields, timeout=5)
                assert added.status_code == 200
                if index == 1:
                    row = next(ap for ap in client.get("/api/aps").json()["aps"]
                               if ap["id"] == added.json()["id"])
                    assert row["pending_fingerprint"] == fingerprint
                    assert row["last_error"] == "trust_pending"
                    trust_url = f"/api/devices/{row['id']}/trust"
                    assert client.post(trust_url, json={"fingerprint": "00" * 32}).status_code == 409
                    assert client.post(trust_url, json={"fingerprint": fingerprint}).status_code == 204
            else:
                added = client.post("/api/aps", data=fields)
                assert added.status_code == 200

        deadline = time.monotonic() + 5
        while True:
            response = client.get("/api/aps")
            assert response.status_code == 200
            aps = {row["ip"]: row for row in response.json()["aps"]}
            if all(aps[ip]["last_seen"] for ip in ips) or time.monotonic() >= deadline:
                break
            time.sleep(0.05)

        for device in fake_tachyons:
            ap = aps[device.ip]
            assert ap["last_seen"]
            assert not ap["last_error"]
            assert ap["firmware_version"] == device.firmware
            if target.name == "rust":
                assert ap["status"] == "online"
                assert ap["last_seen_at"]
                assert ap["verified_serial"] == f"acceptance-{device.ip}"
