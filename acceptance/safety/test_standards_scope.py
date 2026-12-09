"""Black-box contracts for standards drift and scope inheritance."""

import pytest

from acceptance.auth import complete_setup, login

ISSUE_STANDARDS = "https://github.com/sixtyops/manager/issues/1080"
ISSUE_SCOPE = "https://github.com/sixtyops/manager/issues/1091"


@pytest.mark.known_bug(
    reason="Python has no scoped standards or managed-field drift auto-fix contract.",
    issue=ISSUE_STANDARDS,
)
def test_managed_drift_is_fixed_in_a_job_and_audited(manager, admin_password):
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
        assert any(row["field"] == "ntp" for row in drift.json()["items"])
        jobs = client.get("/api/config-jobs")
        assert jobs.status_code == 200
        assert any(row["reason"] == "standards_drift" for row in jobs.json()["items"])
        audit = client.get("/api/audit")
        assert audit.status_code == 200
        assert any(row["action"] == "write" for row in audit.json()["items"])


@pytest.mark.known_bug(
    reason="Python has no standards inheritance, override order, or source-level response.",
    issue=ISSUE_SCOPE,
)
def test_scope_override_reports_source_level(manager, admin_password):
    with manager.client() as client:
        complete_setup(client, admin_password)
        login(client, "admin", admin_password)

        for scope, address in (
            ({"level": "fleet", "id": "all"}, "192.0.2.20"),
            ({"level": "site", "id": "acceptance-site"}, "192.0.2.21"),
        ):
            saved = client.post(
                "/api/standards", json={"scope": scope, "fields": {"ntp": address}}
            )
            assert saved.status_code == 201

        resolved = client.get("/api/standards?scope=site:acceptance-site")
        assert resolved.status_code == 200
        assert resolved.json()["fields"]["ntp"] == "192.0.2.21"
        assert resolved.json()["source_level"]["ntp"] == "site"
