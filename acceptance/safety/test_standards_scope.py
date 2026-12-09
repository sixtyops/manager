"""Black-box contracts for standards drift and scope inheritance."""

import json
import secrets
import sqlite3

import pytest

from acceptance.auth import complete_setup, login

ISSUE_STANDARDS = "https://github.com/sixtyops/manager/issues/1080"
ISSUE_SCOPE = "https://github.com/sixtyops/manager/issues/1091"


@pytest.mark.known_bug(
    reason="Python has no scoped standards or managed-field drift auto-fix contract.",
    issue=ISSUE_STANDARDS,
)
def test_managed_drift_autofix(manager, admin_password):
    with manager.client() as client:
        complete_setup(client, admin_password)
        login(client, "admin", admin_password)

        saved = client.post(
            "/api/standards",
            json={"scope": {"level": "site", "id": "acceptance-site"}, "fields": {"ntp": "192.0.2.10"}},
        )
        assert saved.status_code == 201
        drift = client.get("/api/standards/drift")
        assert drift.status_code == 200
        ntp_drift = next(row for row in drift.json()["items"] if row["field"] == "ntp")
        assert ntp_drift["expected"] == "192.0.2.10"
        jobs = client.get("/api/config-jobs")
        assert jobs.status_code == 200
        job = next(row for row in jobs.json()["items"] if row["reason"] == "standards_drift")
        assert job["status"] == "completed"
        assert job["outcome"] == "fixed_next_window"
        assert job["window"] == "next"
        resolved = client.get("/api/standards?scope=site:acceptance-site")
        assert resolved.status_code == 200
        assert resolved.json()["fields"]["ntp"] == "192.0.2.10"
        audit = client.get("/api/audit")
        assert audit.status_code == 200
        row = next(row for row in audit.json()["items"] if row.get("job_id") == job["id"])
        assert row["action"] == "standards_drift_autofix"
        assert row["result"] == "success"
        assert row["actor"] == "scheduler"


def create_inventory(client):
    setup = client.post("/api/recovery/setup", json={})
    assert setup.status_code == 201
    verified = client.post(
        "/api/recovery/verify", json={"recovery_key": setup.json()["recovery_key"]}
    )
    assert verified.status_code == 200
    sites = []
    for name in ("AP site", "CPE site"):
        site = client.post("/api/sites", json={"name": name})
        assert site.status_code == 200
        sites.append(site.json()["id"])

    devices = []
    for index, (role, vendor, model) in enumerate(
        (("ap", "acme", "ap-1"), ("cpe", "cpeco", "cpe-1"))
    ):
        device = client.post(
            "/api/devices",
            json={
                "ip": f"192.0.2.{30 + index}",
                "site_id": sites[index],
                "vendor": vendor,
                "model": model,
                "role": role,
                "parent_device_id": devices[0] if devices else None,
                "username": "test-user",
                "password": secrets.token_urlsafe(20),
            },
        )
        assert device.status_code == 200
        devices.append(device.json()["id"])
    return *sites, *devices


def save(client, level, scope_id, fields):
    return client.post(
        "/api/standards",
        json={"scope": {"level": level, "id": str(scope_id)}, "fields": fields},
    )


def read(client, scope):
    response = client.get("/api/standards", params={"scope": scope})
    assert response.status_code == 200
    return response.json()


@pytest.mark.known_bug(
    reason="Python has no standards inheritance, override order, or source-level response.",
    issue=ISSUE_SCOPE,
    raises=AssertionError,
)
def test_scope_inheritance(admin_client):
    ap_site, cpe_site, ap, cpe = create_inventory(admin_client)
    ap_scope = f"device:{ap}"
    cpe_scope = f"device:{cpe}"

    def save_ntp(level, scope_id, host):
        value = f"192.0.2.{host}"
        result = save(admin_client, level, scope_id, {"ntp": value})
        assert result.status_code == 201
        return value

    def assert_source(scope, level, scope_id, value):
        resolved = read(admin_client, scope)
        assert resolved["fields"]["ntp"] == value
        assert resolved["source_level"]["ntp"] == level
        assert resolved["source_id"]["ntp"] == str(scope_id)
        assert resolved["revision"]["ntp"] == 1

    global_ntp = save_ntp("global", "all", 20)
    assert_source(ap_scope, "global", "all", global_ntp)
    ap_vendor_ntp = save_ntp("vendor", "acme", 21)
    assert_source(ap_scope, "vendor", "acme", ap_vendor_ntp)
    assert_source(cpe_scope, "global", "all", global_ntp)
    cpe_vendor_ntp = save_ntp("vendor", "cpeco", 22)
    assert_source(cpe_scope, "vendor", "cpeco", cpe_vendor_ntp)
    save_ntp("model", "acme:ap-1", 23)
    assert_source(cpe_scope, "vendor", "cpeco", cpe_vendor_ntp)
    cpe_model_ntp = save_ntp("model", "cpeco:cpe-1", 24)
    assert_source(cpe_scope, "model", "cpeco:cpe-1", cpe_model_ntp)
    save_ntp("site", ap_site, 25)
    assert_source(cpe_scope, "model", "cpeco:cpe-1", cpe_model_ntp)
    cpe_site_ntp = save_ntp("site", cpe_site, 26)
    assert_source(cpe_scope, "site", cpe_site, cpe_site_ntp)
    # Part 2 adds the AP-group precedence step between site and AP.
    ap_ntp = save_ntp("ap", ap, 27)
    assert_source(ap_scope, "ap", ap, ap_ntp)
    assert_source(cpe_scope, "ap", ap, ap_ntp)
    cpe_ntp = save_ntp("cpe", cpe, 28)
    assert_source(cpe_scope, "cpe", cpe, cpe_ntp)


@pytest.mark.known_bug(
    reason="Python has no revision-checked standards assignments.",
    issue=ISSUE_SCOPE,
    raises=AssertionError,
)
def test_override_removal_and_same_scope_conflict(manager, admin_client, admin_password):
    ap_site, _, ap, _ = create_inventory(admin_client)
    scope = f"device:{ap}"
    explicit_scope = f"site:{ap_site}"
    fallback = "192.0.2.20"
    override = "192.0.2.21"
    assert save(admin_client, "global", "all", {"ntp": fallback}).status_code == 201
    created = save(admin_client, "site", ap_site, {"ntp": override})
    assert created.status_code == 201
    assignment = created.json()["assignments"]["ntp"]
    path = f"/api/standards/assignments/{assignment['id']}"
    assert read(admin_client, explicit_scope)["assignments"]["ntp"] == assignment

    repeated = save(admin_client, "site", ap_site, {"ntp": override})
    assert repeated.status_code == 200
    assert repeated.json() == created.json()
    conflict = save(admin_client, "site", ap_site, {"enabled": True, "ntp": fallback})
    assert conflict.status_code == 409
    assert read(admin_client, explicit_scope)["fields"] == {"ntp": override}
    assert admin_client.put(path, json={"value": fallback, "revision": 99}).status_code == 409
    assert read(admin_client, scope)["fields"] == {"ntp": override}

    edited = admin_client.put(path, json={"value": "192.0.2.22", "revision": 1})
    assert edited.status_code == 200
    assert edited.json()["assignments"]["ntp"] == {"id": assignment["id"], "revision": 2}
    assert read(admin_client, scope)["revision"]["ntp"] == 2
    assert admin_client.request("DELETE", path, json={"revision": 1}).status_code == 409
    assert read(admin_client, scope)["source_level"]["ntp"] == "site"

    assert admin_client.post(
        "/api/users", json={"username": "operator", "role": "operator", "password": admin_password}
    ).status_code == 200
    with manager.client() as operator:
        url = "/api/standards"
        assert operator.get(url, params={"scope": scope}).status_code == 401
        login(operator, "operator", admin_password)
        assert read(operator, scope)["fields"]["ntp"] == "192.0.2.22"
        assert save(operator, "site", ap_site, {"enabled": True}).status_code == 403
        assert operator.put(path, json={"value": fallback, "revision": 2}).status_code == 403
        assert operator.request("DELETE", path, json={"revision": 2}).status_code == 403

    assert admin_client.request("DELETE", path, json={"revision": 2}).status_code == 204
    resolved = read(admin_client, scope)
    assert resolved["fields"] == {"ntp": fallback}
    assert resolved["source_level"] == {"ntp": "global"}
    assert read(admin_client, explicit_scope)["assignments"] == {}

    secret_id = "test.snmp"
    staged = admin_client.post(
        "/api/secrets", json={"name": secret_id, "value": secrets.token_urlsafe(24)}
    )
    assert staged.status_code == 201
    version = staged.json()["version"]
    fields = {"snmp": {"secret": {"id": secret_id, "version": version}}}
    saved = save(admin_client, "site", ap_site, fields)
    assert saved.status_code == 201
    for data in (saved.json(), read(admin_client, explicit_scope), read(admin_client, scope)):
        assert data["fields"]["snmp"] == {"redacted": True}
        assert secret_id not in json.dumps(data)
    fields["snmp"]["secret"]["version"] += 1
    assert save(admin_client, "global", "all", fields).status_code == 409

    with sqlite3.connect(f"{manager.db_path.as_uri()}?mode=ro", uri=True) as database:
        events = database.execute(
            "SELECT action, actor, detail_json FROM audit_events "
            "WHERE action IN ('standard.saved', 'standard.removed') ORDER BY id"
        ).fetchall()
    assert [(action, actor) for action, actor, _ in events] == [
        ("standard.saved", "admin"),
        ("standard.saved", "admin"),
        ("standard.saved", "admin"),
        ("standard.removed", "admin"),
        ("standard.saved", "admin"),
    ]
    assert [json.loads(detail) for _, _, detail in events] == [
        {"scope_level": "global", "scope_id": "all", "field": "ntp", "revision": 1},
        {"scope_level": "site", "scope_id": str(ap_site), "field": "ntp", "revision": 1},
        {"scope_level": "site", "scope_id": str(ap_site), "field": "ntp", "revision": 2},
        {"scope_level": "site", "scope_id": str(ap_site), "field": "ntp", "revision": 2},
        {"scope_level": "site", "scope_id": str(ap_site), "field": "snmp", "revision": 1},
    ]
