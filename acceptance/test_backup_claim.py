"""Check public access and the backup trust requirement."""

import pytest

from .auth import complete_setup, login


def test_unverified_backup_preserves_empty_history(target, admin_password):
    if target.name != "rust":
        pytest.skip("This test uses Rust inventory and trust contracts.")

    with target.start() as manager, manager.client() as admin, manager.client() as viewer:
        complete_setup(admin, admin_password)
        login(admin, "admin", admin_password)
        setup = admin.post("/api/recovery/setup", json={})
        assert setup.status_code == 201
        verified = admin.post("/api/recovery/verify", json={
            "recovery_key": setup.json()["recovery_key"],
        })
        assert verified.status_code == 200
        site = admin.post("/api/sites", json={"name": "Backup test"})
        assert site.status_code == 200
        device = admin.post("/api/devices", json={
            "ip": "127.0.0.1", "site_id": site.json()["id"], "vendor": "tachyon",
            "model": "TNA-303X", "role": "ap", "username": "admin", "password": "fake-password",
        })
        assert device.status_code == 200

        path = "/api/configs/127.0.0.1"
        operation = {"operation_id": "unverified-test"}
        assert viewer.get(path).status_code == 401
        account = admin.post("/api/users", json={
            "username": "viewer", "password": admin_password, "role": "viewer",
        })
        assert account.status_code == 200
        login(viewer, "viewer", admin_password)
        assert viewer.post(f"{path}/poll", json=operation).status_code == 403
        refused = admin.post(f"{path}/poll", json=operation)
        assert refused.status_code == 409
        assert "verified certificate" in refused.json()["detail"]
        assert admin.get(f"{path}/poll/unverified-test").status_code == 404
        history = viewer.get(path, params={"limit": 1, "offset": 1})
        assert history.status_code == 200
        assert history.json() == {"history": []}
        assert viewer.get(f"{path}/latest").status_code == 404
        assert viewer.get(f"{path}/snapshot/1").status_code == 404
