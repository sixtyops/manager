"""Black-box contracts for standards drift and scope inheritance."""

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


@pytest.mark.known_bug(
    reason="Python has no standards inheritance, override order, or source-level response.",
    issue=ISSUE_SCOPE,
)
def test_scope_inheritance(manager, admin_password):
    with manager.client() as client:
        complete_setup(client, admin_password)
        login(client, "admin", admin_password)

        scopes = (
            ("global", "all"),
            ("vendor", "acme"),
            ("model", "acme:ap-1"),
            ("site", "acceptance-site"),
            ("ap_group", "acceptance-group"),
            ("ap", "acceptance-ap"),
            ("cpe", "acceptance-cpe"),
        )
        for index, (level, scope_id) in enumerate(scopes, start=20):
            scope = {"level": level, "id": scope_id}
            address = f"192.0.2.{index}"
            saved = client.post(
                "/api/standards", json={"scope": scope, "fields": {"ntp": address}}
            )
            assert saved.status_code == 201

        # Device reads must resolve all applicable layers, including device metadata.
        for device_id, expected, source in (
            ("acceptance-ap", "192.0.2.25", "ap"),
            ("acceptance-cpe", "192.0.2.26", "cpe"),
        ):
            resolved = client.get(f"/api/standards?scope=device:{device_id}")
            assert resolved.status_code == 200
            assert resolved.json()["fields"]["ntp"] == expected
            assert resolved.json()["source_level"]["ntp"] == source
