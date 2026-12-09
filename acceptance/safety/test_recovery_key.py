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
    reason="The Python target has no lease generation or durable pending-write state. Exact state, generation, and recovery stage after expiry and restart remain pending.",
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
    reason="Python has no built-in recovery key, atomic restore, all-row rotation, or secret redaction contract.",
    issue=ISSUE_RECOVERY,
)
def test_recovery_key_done_when_contract(manager, admin_password):
    secret = "acceptance-secret-marker-7f31"
    with manager.client() as client:
        complete_setup(client, admin_password)
        login(client, "admin", admin_password)

        created = client.post(
            "/api/secrets", json={"name": "device-password", "value": secret}
        )
        assert created.status_code == 201
        secret_id = created.json()["secret_id"]

        backup = client.post("/api/backups", json={})
        assert backup.status_code == 201
        backup_id = backup.json()["backup_id"]
        backup_bytes = client.get(f"/api/backups/{backup_id}/download").content
        assert secret.encode() not in backup_bytes
        # The archive must not contain a plaintext key or a decryptable secret.
        assert b"new-recovery-key" not in backup_bytes
        assert b"recovery_key" not in backup_bytes.lower()

        before = client.get(f"/api/secrets/{secret_id}").json()
        no_key = client.post("/api/recovery/restore", json={"backup_id": backup_id})
        assert no_key.status_code == 400
        assert no_key.json()["message"] == "Supply this installation's recovery key."
        wrong_key = client.post(
            "/api/recovery/restore", json={"backup_id": backup_id, "recovery_key": "wrong-key"}
        )
        assert wrong_key.status_code == 400
        assert wrong_key.json()["message"] == "Check the recovery key and backup integrity."
        after = client.get(f"/api/secrets/{secret_id}").json()
        assert after == before
        assert after["value"] == secret

        rotated = client.post("/api/recovery/rotate", json={"new_key": "new-recovery-key"})
        assert rotated.status_code == 200
        assert rotated.json()["status"] == "complete"
        assert client.get(f"/api/secrets/{secret_id}").json()["value"] == secret

        # Legacy import is pending: Manager 2.0.0 is a fresh install with no 1.x import.

        leaked_responses = [
            client.get(f"/api/snapshots/{secret_id}"),
            client.get(f"/api/diffs/{secret_id}"),
            client.get("/api/logs"),
            client.post("/api/config-jobs/preview", json={"secret_id": secret_id}),
            client.get(f"/api/backups/{backup_id}/download"),
        ]
        assert all(response.status_code < 500 for response in leaked_responses)
        assert all(secret.encode() not in response.content for response in leaked_responses)

        audit = client.get("/api/audit")
        assert audit.status_code == 200
        recovery_rows = [row for row in audit.json()["items"] if row["action"] == "recovery_restore"]
        assert recovery_rows
        assert all(row.get("action") and row.get("result") and row.get("actor") for row in recovery_rows)
