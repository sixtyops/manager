def test_python_polls_fake_tachyon_online_with_firmware(admin_client, fake_tachyon):
    added = admin_client.post("/api/aps", data={
        "ip": fake_tachyon.ip, "username": "admin", "password": "fake-password",
    })
    assert added.status_code == 200, added.text
    response = admin_client.get("/api/aps")
    assert response.status_code == 200
    ap = next(row for row in response.json()["aps"] if row["ip"] == fake_tachyon.ip)
    assert ap["status"] == "online"
    assert ap["firmware_version"] == "1.0.0"
