"""Check public access to empty snapshot history."""


from .auth import complete_setup, login


def test_viewer_can_read_empty_snapshot_history(target, admin_password):

    with target.start() as manager, manager.client() as admin, manager.client() as viewer:
        complete_setup(admin, admin_password)
        login(admin, "admin", admin_password)
        setup = admin.post("/api/recovery/setup", json={})
        assert setup.status_code == 201
        verified = admin.post("/api/recovery/verify", json={
            "recovery_key": setup.json()["recovery_key"],
        })
        assert verified.status_code == 200
        site = admin.post("/api/sites", json={"name": "History test"})
        assert site.status_code == 200
        device = admin.post("/api/devices", json={
            "ip": "127.0.0.1", "site_id": site.json()["id"], "vendor": "tachyon",
            "model": "TNA-303X", "role": "ap", "username": "admin", "password": "fake-password",
        })
        assert device.status_code == 200

        path = "/api/configs/127.0.0.1"
        for suffix in ("", "/latest", "/snapshot/1"):
            assert viewer.get(f"{path}{suffix}").status_code == 401
        account = admin.post("/api/users", json={
            "username": "viewer", "password": admin_password, "role": "viewer",
        })
        assert account.status_code == 200
        login(viewer, "viewer", admin_password)
        history = viewer.get(path, params={"limit": 1, "offset": 1})
        assert history.status_code == 200
        assert history.json() == {"history": []}
        assert viewer.get(f"{path}/latest").status_code == 403
        assert viewer.get(f"{path}/snapshot/1").status_code == 403
        assert viewer.get(f"{path}/diff", params={"a": 1, "b": 2}).status_code == 403
        assert viewer.get(f"{path}/download").status_code == 403
        assert viewer.get("/api/configs/export").status_code == 403
