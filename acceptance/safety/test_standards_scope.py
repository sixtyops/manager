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

        # Each device has metadata for every lower level. Set the expected
        # level last in the hierarchy and leave all higher levels unset.
        # This makes each row prove one precedence step and its source.
        cases = (
            ("global", "all"),
            ("vendor", "acme"),
            ("model", "acme:ap-1"),
            ("site", "acceptance-site"),
            ("ap_group", "acceptance-group"),
            ("ap", "acceptance-ap"),
            ("cpe", "acceptance-cpe"),
        )
        for index, (level, scope_id) in enumerate(cases):
            scopes = [("global", "all")]
            if index >= 1:
                scopes.append(("vendor", "acme"))
            if index >= 2:
                scopes.append(("model", "acme:ap-1"))
            if index >= 3:
                scopes.append(("site", "acceptance-site"))
            if index >= 4:
                scopes.append(("ap_group", "acceptance-group"))
            if index >= 5:
                scopes.append(("ap", "acceptance-ap"))
            if level == "cpe":
                # CPE metadata has its own vendor and model, independent of AP.
                scopes[1] = ("vendor", "cpeco")
                scopes[2] = ("model", "cpeco:cpe-1")
            scopes.append((level, scope_id))
            expected = None
            for value_index, (scope_level, target_id) in enumerate(scopes, start=20):
                address = f"192.0.2.{value_index}"
                saved = client.post(
                    "/api/standards",
                    json={"scope": {"level": scope_level, "id": target_id},
                          "fields": {"ntp": address}},
                )
                assert saved.status_code == 201
                if scope_level == level:
                    expected = address

            device_id = "acceptance-cpe" if level == "cpe" else "acceptance-ap"
            resolved = client.get(f"/api/standards?scope=device:{device_id}")
            assert resolved.status_code == 200
            assert resolved.json()["fields"]["ntp"] == expected
            assert resolved.json()["source_level"]["ntp"] == level
