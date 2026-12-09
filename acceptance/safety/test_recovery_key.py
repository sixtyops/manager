"""Black-box recovery-key and uncertain-write recovery contracts."""

import pytest

from acceptance.auth import complete_setup, login

ISSUE_RECOVERY = "https://github.com/sixtyops/manager/issues/1083"
ISSUE_WRITE = "https://github.com/sixtyops/manager/issues/1075"


@pytest.mark.known_bug(
    reason="Python does not support separate recovery keys, safe restore failure, or key rotation.",
    issue=ISSUE_RECOVERY,
)
def test_backup_restore_requires_recovery_key_and_rotation_preserves_store(manager, admin_password):
    with manager.client() as client:
        complete_setup(client, admin_password)
        login(client, "admin", admin_password)

        backup = client.post("/api/backups", json={})
        assert backup.status_code == 201
        backup_id = backup.json()["backup_id"]

        wrong = client.post(
            "/api/recovery/restore", json={"backup_id": backup_id, "recovery_key": "wrong-key"}
        )
        assert wrong.status_code == 400
        assert "recovery key" in wrong.json()["message"].lower()
        assert client.get("/api/healthz").status_code == 200

        rotated = client.post("/api/recovery/rotate", json={"new_key": "new-test-key"})
        assert rotated.status_code == 200
        assert rotated.json()["status"] == "complete"

        exported = client.get(f"/api/backups/{backup_id}/download")
        assert exported.status_code == 200
        assert b"new-test-key" not in exported.content


@pytest.mark.known_bug(
    reason="Python has no durable pre-dispatch intent and read-back recovery after a reply is lost.",
    issue=ISSUE_WRITE,
)
def test_recovery_reads_back_before_retry_after_accepted_write_disconnects(manager, admin_password):
    """T2 fake hook `accept_write_then_disconnect` is pending in issue #1095."""
    with manager.client() as client:
        complete_setup(client, admin_password)
        login(client, "admin", admin_password)

        queued = client.post(
            "/api/config-jobs",
            json={
                "device_id": "acceptance-device",
                "changes": {"ntp": "192.0.2.30"},
                "fake_fault": "accept_write_then_disconnect",
            },
        )
        assert queued.status_code == 202
        job_id = queued.json()["job_id"]

        recovered = client.post(f"/api/config-jobs/{job_id}/recover", json={})
        assert recovered.status_code == 200
        assert recovered.json()["readback"] == "matches"
        assert recovered.json()["retry_dispatched"] is False


@pytest.mark.known_bug(
    reason="Python has no lease generation or durable pending-write state across restart.",
    issue="https://github.com/sixtyops/manager/issues/1077",
)
def test_restart_during_lease_does_not_replay_uncertain_write(target, admin_password):
    with target.start() as manager, manager.client() as client:
        complete_setup(client, admin_password)
        login(client, "admin", admin_password)
        queued = client.post(
            "/api/config-jobs", json={"operation_key": "restart-lease", "site_id": "site-a"}
        )
        assert queued.status_code == 202
        job_id = queued.json()["job_id"]

    with target.start() as restarted, restarted.client() as client:
        login(client, "admin", admin_password)
        job = client.get(f"/api/config-jobs/{job_id}")
        assert job.status_code == 200
        assert job.json()["state"] in {"recovering", "held"}
        assert job.json()["retry_dispatched"] is False


@pytest.mark.known_bug(
    reason="Python has no atomic admission check against persistent global Stop.",
    issue="https://github.com/sixtyops/manager/issues/1074",
)
def test_stop_racing_with_admission_denies_new_write(manager, admin_password):
    with manager.client() as client:
        complete_setup(client, admin_password)
        login(client, "admin", admin_password)
        stopped = client.post("/api/config/stop", json={"reason": "race test"})
        assert stopped.status_code == 200
        queued = client.post(
            "/api/config-jobs", json={"device_id": "device-a", "changes": {"ntp": "192.0.2.31"}}
        )
        assert queued.status_code == 409
