"""Check read-only multi-vendor standards drift through the public API."""

import json
import sqlite3

import pytest

from .auth import complete_setup, login
from .fakes.server import serve_fake_devices
from .fakes.tachyon import FakeTachyonConfig, _capture
from .test_backup_config import finished_backup, wait_for
from .test_inventory import verify_inventory_recovery


def _tachyon_handler(ntp, events):
    config = _capture("management_zone_dhcp") | {
        "system": {"users": [{"username": "fake-admin", "password_hash": "synthetic-marker"}]},
        "services": {
            "ntp": {"enabled": True, "servers": [ntp]},
            "remote_syslog": {"enabled": False, "port": 5514, "proto": "tcp", "mode": "local"},
            "snmp": {"enabled": True, "v2": {"ro": {"enabled": True, "community": "synthetic-community"}}},
        },
    }
    handler = FakeTachyonConfig(config, "1.15.1-rev-8541", events).handler()
    system = json.loads(handler.replies[("/cgi.lua/status", "system")])
    system["system"]["model"] = "TNA-301"
    handler.replies[("/cgi.lua/status", "system")] = json.dumps(system).encode()
    return handler


@pytest.mark.known_bug(
    reason="Python v1 does not implement the v2 Rust /api/standards/drift endpoint.",
    issue="https://github.com/sixtyops/manager/issues/1305",
)
def test_standards_drift_auth_readback_filters_paging_and_secret_redaction(target, admin_password):
    ips = ("127.0.0.1", "::1")
    read_events = []
    handlers = {
        ips[0]: _tachyon_handler("time.expected.example", read_events),
        ips[1]: _tachyon_handler("time.drift.example", read_events),
    }
    with serve_fake_devices(handlers) as fingerprint:
        with target.start(fake_device_ips=ips) as manager, manager.client() as admin:
            assert admin.get("/api/standards/drift").status_code == 401
            complete_setup(admin, admin_password)
            login(admin, "admin", admin_password)
            with manager.client() as operator:
                assert admin.post("/api/users", json={
                    "username": "drift-reader", "password": admin_password, "role": "operator",
                }).status_code == 200
                login(operator, "drift-reader", admin_password)
                verify_inventory_recovery(admin)
                site_id = setup_site_without_recovery(admin)
                device_ids = []
                for ip in ips:
                    device_ids.append(register_and_pin(admin, ip, fingerprint, site_id))
                missing = admin.post("/api/devices", json={
                    "site_id": site_id, "ip": "127.0.0.2", "role": "ap",
                    "vendor": "tachyon", "model": "TNA-301",
                    "username": "operator", "password": "synthetic-device-password",
                })
                assert missing.status_code == 200, missing.text
                device_ids.append(missing.json()["id"])
                for index, ip in enumerate(ips):
                    path = start_backup(operator, ip, f"drift-{index}")
                    result = finished_backup(operator, path)
                    assert result["success"] is True
                with sqlite3.connect(manager.db_path) as database:
                    secret_id, secret_version = database.execute(
                        "SELECT secret_id, secret_version FROM devices WHERE id=?", (device_ids[0],),
                    ).fetchone()
                saved = admin.post("/api/standards", json={
                    "scope": {"level": "global", "id": "all"},
                    "fields": {
                        "ntp": "time.expected.example",
                        "snmp": {"secret": {"id": secret_id, "version": secret_version}},
                    },
                })
                assert saved.status_code == 201, saved.text
                result = operator.get("/api/standards/drift", params={"limit": 2})
                assert result.status_code == 200, result.text
                payload = result.json()
                assert payload["summary"] == {"compliant": 1, "drift": 1, "unknown": 4, "total": 6}
                assert payload["total"] == 6
                assert len(payload["items"]) == 2
                assert payload["next_offset"] == 2
                drift = operator.get("/api/standards/drift", params={"status": "drift"}).json()
                assert drift["summary"] == payload["summary"]
                assert drift["total"] == 1
                assert drift["items"][0]["status"] == "drift"
                second = operator.get("/api/standards/drift", params={"offset": 2, "limit": 2}).json()
                assert second["items"][0]["device_id"] >= payload["items"][-1]["device_id"]
                encoded = result.text + drift.__repr__()
                assert "synthetic-community" not in encoded
                assert "synthetic-device-password" not in encoded
                assert not any(event[0] in {"write", "dry_run"} for event in read_events)
                page = admin.get("/")
                assert page.status_code == 200
                assert 'src="/static/start.js"' in page.text
                assert "standards/drift" in admin.get("/static/app.js").text
                assert "'unsafe-inline'" not in page.headers["content-security-policy"]


def setup_site_without_recovery(admin):
    site = admin.post("/api/sites", json={"name": "Standards drift"})
    assert site.status_code == 200
    return site.json()["id"]


def register_and_pin(admin, ip, fingerprint, site_id):
    added = admin.post("/api/devices", json={
        "site_id": site_id, "ip": ip, "role": "ap", "vendor": "tachyon",
        "model": "TNA-301", "username": "operator", "password": "synthetic-device-password",
    })
    assert added.status_code == 200, added.text
    device_id = added.json()["id"]
    path = f"/api/configs/{ip}/poll"
    assert admin.post(path, headers={"Idempotency-Key": f"unverified-{device_id}"}).status_code == 409
    assert admin.post(path).status_code == 400

    def approve_pending_pin():
        response = admin.post(
            f"/api/devices/{device_id}/pin-approval", json={"fingerprint": fingerprint},
        )
        assert response.status_code in (204, 409)
        return response.status_code == 204

    wait_for(approve_pending_pin)
    wait_for(lambda: any(
        device["id"] == device_id and device["status"] == "online"
        for device in admin.get("/api/aps").json()["aps"]
    ))
    return device_id


def start_backup(client, ip, operation):
    def begin():
        started = client.post(f"/api/configs/{ip}/poll", headers={"Idempotency-Key": operation})
        if started.status_code == 503:
            return None
        assert started.status_code == 202, started.text
        return started.json()["status_url"]

    return wait_for(begin, seconds=20)
