"""Black-box tests for device change classes and staged jobs."""

import secrets

import pytest

from acceptance.auth import complete_setup, login

from .test_standards_scope import create_inventory, read, save

ISSUE_STAGES = "https://github.com/sixtyops/manager/issues/1078"


class PreviewNotFound(AssertionError):
    pass


@pytest.mark.known_bug(
    reason="Python returns HTTP 404 from POST /api/config-jobs/preview.",
    issue="https://github.com/sixtyops/manager/issues/1162",
    raises=PreviewNotFound,
)
def test_unknown_change_class_has_no_apply_path(admin_client):
    client = admin_client
    preview_path = "/api/config-jobs/preview"
    draft = {
        "scope": {"level": "global", "id": "all"},
        "apply_method": "live",
        "standard": {"channel": 11},
    }
    empty = client.post(preview_path, json=draft)
    if empty.status_code == 404:
        raise PreviewNotFound("POST /api/config-jobs/preview returned HTTP 404.")
    assert empty.status_code == 200

    _, _, ap, _ = create_inventory(client)
    draft["scope"] = {"level": "ap", "id": str(ap)}
    preview = client.post(preview_path, json=draft)
    assert preview.status_code == 200
    plan = preview.json()
    assert plan["state"] == "held"
    assert plan["proof"] is None
    assert ap in [target["device_id"] for target in plan["targets"]]
    assert plan["change_class"] == "Unknown"

    headers = {"Idempotency-Key": "unknown-change-contract"}
    path = "/api/config-jobs/approve"
    marker = "synthetic-approval-marker"
    malformed = client.post(path, headers=headers, json={"draft": marker})
    if marker in malformed.text:
        pytest.fail("Approval returned the malformed value.", pytrace=False)
    assert malformed.status_code == 400
    assert malformed.json() == {"detail": "Check the submitted fields."}

    response = client.post(path, headers=headers, json={"draft": draft, "proof": plan["proof"]})
    assert response.status_code == 422
    assert response.json()["change_class"] == "Unknown"
    assert client.get("/api/config-jobs", headers=headers).status_code == 404
    audit = client.get("/api/audit", params={"action": "write"})
    assert audit.status_code == 200
    assert audit.json()["total"] == 0


@pytest.mark.known_bug(
    reason="Python has no staged job runner with held-state rollback after a failed health gate.",
    issue=ISSUE_STAGES,
)
def test_failed_stage_holds_job_and_rolls_back(manager, admin_password):
    with manager.client() as client:
        complete_setup(client, admin_password)
        login(client, "admin", admin_password)

        queued = client.post(
            "/api/config-jobs",
            json={"site_id": "acceptance-site", "stages": ["ap", "site", "fleet"]},
        )
        assert queued.status_code == 202
        job_id = queued.json()["job_id"]

        job = client.get(f"/api/config-jobs/{job_id}")
        assert job.status_code == 200
        assert job.json()["state"] == "held"
        assert job.json()["failed_check"]
        assert job.json()["rollback_state"] == "complete"


@pytest.mark.known_bug(
    reason="Python returns HTTP 404 from POST /api/config-jobs/preview.",
    issue="https://github.com/sixtyops/manager/issues/1162",
    raises=PreviewNotFound,
)
def test_preview_reports_gaps_and_blast_radius_without_writes(admin_client):
    client = admin_client
    path = "/api/config-jobs/preview"
    payload = {"scope": {"level": "global", "id": "all"}, "apply_method": "live"}
    marker = secrets.token_hex(16)
    invalid = client.post(path, json=payload | {"standard": {"channel": marker}})
    if invalid.status_code == 404:
        raise PreviewNotFound("POST /api/config-jobs/preview returned HTTP 404.")
    assert invalid.status_code == 400
    assert invalid.json()["schema_errors"] == ["Check the value for Channel."]
    if marker in invalid.text:
        pytest.fail("Preview returned the invalid field value.", pytrace=False)

    ap_site, cpe_site, ap, cpe = create_inventory(client)
    assert save(client, "global", "all", {"channel": 11}).status_code == 201
    assert save(client, "cpe", cpe, {"channel": 36}).status_code == 201
    staged = client.post("/api/secrets", json={"name": marker, "value": secrets.token_urlsafe(24)})
    assert staged.status_code == 201
    settings = {
        "timezone": "Etc/UTC", "schedule_enabled": True,
        "schedule_days": "mon,tue,wed,thu,fri,sat,sun",
        "schedule_start_hour": 3, "schedule_end_hour": 4,
    }
    assert client.put("/api/settings", json=settings).status_code == 200

    def snapshot():
        return (
            read(client, "global:all"),
            read(client, f"device:{cpe}"),
            *(client.get(path).json() for path in (
                "/api/audit", "/api/aps", "/api/cpes", "/api/settings", "/api/config/stop",
            )),
        )

    before = snapshot()
    headers = {"Idempotency-Key": "preview-contract"}
    for key, draft in (
        ("standard", {"channel": 48}),
        ("template", {"fields": {"snmp": {"secret": {"id": marker, "version": 1}}}}),
    ):
        response = client.post(path, json=payload | {key: draft}, headers=headers)
        assert response.status_code == 200
        if marker in response.text:
            pytest.fail("Preview returned a secret reference.", pytrace=False)
        result = response.json()
        assert result["state"] == "held"
        assert result["schema_errors"] == []
        assert result["change_class"] == "Unknown"
        assert [(target["device_id"], target["class"], target["held"], target["firmware"])
                for target in result["targets"]] == [(ap, "Unknown", True, None),
                                                    (cpe, "Unknown", True, None)]
        assert result["blast_radius"] == {
            "ap_ids": [ap], "cpe_count": 1, "offline_cpe_ids": [], "unknown_cpe_ids": [cpe],
        }
        for gap in result["capability_gaps"]:
            assert "firmware_unobserved" in gap["reasons"]
            assert ("secret_unavailable" in gap["reasons"]) == (key == "template")
        assert {(gap["vendor"], gap["model"]) for gap in result["capability_gaps"]} == {
            ("acme", "ap-1"), ("ACME:West", "X1"),
        }
        assert result["window"]["state"] in {"active", "next"}
        assert result["window"]["cutoff_utc_ms"] > 0

    for site_id, device_id in ((ap_site, ap), (cpe_site, cpe)):
        scoped = payload | {"scope": {"level": "site", "id": str(site_id)}, "standard": {"channel": 48}}
        result = client.post(path, json=scoped).json()
        assert [target["device_id"] for target in result["targets"]] == [device_id]
        assert result["blast_radius"]["unknown_cpe_ids"] == [cpe]
    assert snapshot() == before
