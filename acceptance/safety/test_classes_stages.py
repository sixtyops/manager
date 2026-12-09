"""Black-box tests for device change classes and staged jobs."""

import pytest

from acceptance.auth import complete_setup, login

ISSUE_CLASSES = "https://github.com/sixtyops/manager/issues/1076"
ISSUE_STAGES = "https://github.com/sixtyops/manager/issues/1078"


@pytest.mark.known_bug(
    reason="Python has no vendor change-class table or fail-closed Unknown class contract.",
    issue=ISSUE_CLASSES,
)
def test_unknown_change_class_has_no_apply_path(manager, admin_password):
    with manager.client() as client:
        complete_setup(client, admin_password)
        login(client, "admin", admin_password)

        classes = client.get("/api/standards/classes")
        assert classes.status_code == 200
        unknown = next(
            item for item in classes.json()["items"] if item["class"] == "Unknown"
        )
        assert {
            "vendor",
            "model",
            "firmware",
            "apply_method",
            "class",
        } <= unknown.keys()

        apply = client.post(
            "/api/config-jobs",
            json={"device_id": "unknown-device", "changes": {"channel": 11}},
        )
        assert 400 <= apply.status_code < 500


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
