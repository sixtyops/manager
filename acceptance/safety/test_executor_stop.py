"""Black-box contracts for the common write executor and global Stop."""

import pytest

from acceptance.auth import complete_setup, login
from acceptance.fakes.config_write import FakeConfigWrite
from acceptance.safety.executor_recovery import (
    LEASE, job_path, job_status, prepare_job, restarted_client, step,
)
from acceptance.safety.queue_claim import ConfigQueueUnavailable

ISSUE_EXECUTOR = "https://github.com/sixtyops/manager/issues/1073"
ISSUE_STOP = "https://github.com/sixtyops/manager/issues/1074"


def write_audit(client):
    response = client.get("/api/audit")
    assert response.status_code == 200
    return [row for row in response.json()["items"] if row["action"] in {"stop", "write"}]


@pytest.mark.known_bug(
    reason="Python has no common config write executor; the approved job contract is not implemented.",
    issue=ISSUE_EXECUTOR,
)
def test_config_writes_use_the_common_executor(manager, admin_password):
    with manager.client() as client:
        complete_setup(client, admin_password)
        login(client, "admin", admin_password)

        queued = client.post(
            "/api/config-jobs",
            json={"device_id": "acceptance-device", "changes": {"ntp": "192.0.2.1"}},
        )
        assert queued.status_code == 202
        assert queued.json()["job_id"]


@pytest.mark.known_bug(
    reason="Python has no persistent global config Stop or write audit contract.",
    issue=ISSUE_STOP,
)
def test_stop_survives_restart_and_audits_refused_writes(target, admin_password):
    with target.start() as manager, manager.client() as client:
        complete_setup(client, admin_password)
        login(client, "admin", admin_password)
        stopped = client.post("/api/config/stop", json={"reason": "acceptance safety test"})
        assert stopped.status_code == 200
        assert stopped.json()["stopped"] is True

    with target.start() as restarted, restarted.client() as client:
        login(client, "admin", admin_password)
        state = client.get("/api/config/stop")
        assert state.status_code == 200
        assert state.json()["stopped"] is True
        refusal = client.post(
            "/api/config-jobs",
            json={"device_id": "acceptance-device", "changes": {"ntp": "192.0.2.2"}},
        )
        assert refusal.status_code == 409
        rows = write_audit(client)
        assert [(row["action"], row["result"], row["actor"]) for row in rows] == [
            ("write", "result", "admin"),
            ("write", "refused", "admin"),
            ("stop", "accepted", "admin"),
        ]
        assert rows[0]["write_performed"] is False


@pytest.mark.known_bug(
    reason="Python does not serialize Stop with write admission.",
    issue=ISSUE_STOP,
)
def test_stop_racing_admission(manager, admin_password):
    from concurrent.futures import ThreadPoolExecutor
    from threading import Barrier

    with manager.client() as client:
        complete_setup(client, admin_password)
        login(client, "admin", admin_password)

    barrier = Barrier(2, timeout=10)

    def stop():
        with manager.client() as client:
            login(client, "admin", admin_password)
            barrier.wait()
            return client.post("/api/config/stop", json={"reason": "admission race"})

    def admit():
        with manager.client() as client:
            login(client, "admin", admin_password)
            barrier.wait()
            return client.post(
                "/api/config-jobs",
                json={"device_id": "acceptance-device", "changes": {"ntp": "192.0.2.3"}},
            )

    with ThreadPoolExecutor(max_workers=2) as pool:
        stop_response = pool.submit(stop)
        admission_response = pool.submit(admit)
        stopped = stop_response.result()
        admitted = admission_response.result()

    assert stopped.status_code == 200
    assert admitted.status_code in {202, 409}
    with manager.client() as client:
        login(client, "admin", admin_password)
        state = client.get("/api/config/stop")
        assert state.status_code == 200 and state.json()["stopped"] is True
        if admitted.status_code == 202:
            job_id = admitted.json()["job_id"]
            job = client.get(f"/api/config-jobs/{job_id}")
            assert job.status_code == 200
            assert job.json() == {"job_id": job_id, "state": "held"}
        writes = [row for row in write_audit(client) if row["action"] == "write"]
        results = [(row["result"], row["actor"]) for row in writes]
        assert results[:2] == [("result", "admin"), ("refused", "admin")]
        assert writes[0]["write_performed"] is False
        assert results[2:] == ([("accepted", "admin")] if admitted.status_code == 202 else [])
        refused = client.post(
            "/api/config-jobs", json={"device_id": "later", "changes": {"ntp": "192.0.2.4"}}
        )
        assert refused.status_code == 409


@pytest.mark.known_bug(
    reason="Python does not serve GET /api/config/stop for executor recovery.",
    issue=ISSUE_EXECUTOR,
    raises=ConfigQueueUnavailable,
)
def test_disconnect_after_accepted_write(target, admin_password):
    job = prepare_job(target, admin_password)
    fake = FakeConfigWrite()
    with fake.serve() as address:
        assert step(target, job, address, fault="jump_while_pending") == {
            "state": "pending", "blocked": True,
        }
        assert step(target, job, address, 1)["state"] == "unavailable"
        with restarted_client(target, admin_password) as client:
            first = job_status(client, job)
            stopped = client.post("/api/config/stop", json={"reason": "Hold during readback"})
            assert stopped.status_code == 200
        assert first["state"] == "dispatching"
        attempt = first["attempt"]["id"]
        assert first["attempt"]["state"] == "recovery_pending"
        assert fake.values[job["target_id"]] == b"192.0.2.13"
        assert fake.events == [("write", job["target_id"], attempt)]

        assert step(target, job, address, LEASE + 1)["state"] == "resolved"
        with restarted_client(target, admin_password) as client:
            verified = job_status(client, job)
        assert verified["state"] == "done"
        assert verified["attempt"] == {"id": attempt, "state": "succeeded"}
        assert fake.events == [
            ("write", job["target_id"], attempt), ("read", job["target_id"], attempt),
        ]


@pytest.mark.known_bug(
    reason="Python does not serve GET /api/config/stop for executor recovery.",
    issue=ISSUE_EXECUTOR,
    raises=ConfigQueueUnavailable,
)
def test_recover_uncertain_write(target, admin_password):
    job = prepare_job(target, admin_password)
    fake = FakeConfigWrite()
    fake.write_fault = "no_effect"
    with fake.serve() as address:
        assert step(target, job, address, fault="seed_unknown_attempt")["state"] == "pending"
        with restarted_client(target, admin_password) as client:
            attempt = job_status(client, job)["attempt"]["id"]
        target_id = job["target_id"]
        for index, fault in enumerate(("failed", "unknown"), start=1):
            fake.read_fault = fault
            assert step(target, job, address, index * (LEASE + 1))["state"] == "pending"
            with restarted_client(target, admin_password) as client:
                status = job_status(client, job)
            assert status["attempt"] == {"id": attempt, "state": "recovery_pending"}
            assert fake.events == [("write", target_id, attempt)] + [("read", target_id, attempt)] * index

        fake.read_fault = None
        assert step(target, job, address, 3 * (LEASE + 1))["state"] == "resolved"
        with restarted_client(target, admin_password) as client:
            assert job_status(client, job)["attempt"] == {"id": attempt, "state": "no_effect"}
            assert client.put("/api/settings", json={"schedule_enabled": "false"}).status_code == 200
        assert step(target, job, address, 4 * (LEASE + 1))["state"] == "denied"
        assert fake.events == [("write", target_id, attempt)] + [("read", target_id, attempt)] * 3
        with restarted_client(target, admin_password) as client:
            assert client.put("/api/settings", json={"schedule_enabled": "true"}).status_code == 200

        fake.write_fault = "acknowledge"
        assert step(target, job, address, 5 * (LEASE + 1))["state"] == "denied"
        with restarted_client(target, admin_password) as client:
            verified = job_status(client, job)
            audit = client.get("/api/audit", params={"action": "write"})
        assert verified["state"] == "held"
        assert verified["attempt"] == {"id": attempt, "state": "no_effect"}
        assert audit.status_code == 200
        assert sum(item["result"] == "started" for item in audit.json()["items"]) == 1
        assert fake.events == [("write", target_id, attempt)] + [("read", target_id, attempt)] * 3

        with restarted_client(target, admin_password) as client:
            admitted = client.post(
                "/api/config-jobs", json={"device_id": target_id, "changes": {"ntp": "192.0.2.13"}},
            )
            assert admitted.status_code == 202
            unapproved = job | {"job_id": admitted.json()["job_id"]}
        assert step(target, unapproved, address, 6 * (LEASE + 1))["state"] == "denied"
        with restarted_client(target, admin_password) as client:
            refused = job_status(client, unapproved)
            audit_after = client.get("/api/audit", params={"action": "write"})
        assert refused == {"job_id": unapproved["job_id"], "state": "held"}
        assert audit_after.status_code == 200
        assert sum(item["result"] == "started" for item in audit_after.json()["items"]) == 1
        assert fake.events == [("write", target_id, attempt)] + [("read", target_id, attempt)] * 3


@pytest.mark.known_bug(
    reason="Python does not serve GET /api/config/stop for executor recovery.",
    issue=ISSUE_EXECUTOR,
    raises=ConfigQueueUnavailable,
)
def test_cancel_and_crash_require_readback_before_retry(target, admin_password):
    job = prepare_job(target, admin_password)
    fake = FakeConfigWrite()
    with fake.serve() as address:
        step(target, job, address, fault="crash_after_dispatch")
        with restarted_client(target, admin_password) as client:
            assert client.post(f"{job_path(job)}/cancel").status_code == 204
            cancelled = job_status(client, job)
        assert cancelled["cancel_requested"] is True
        attempt = cancelled["attempt"]["id"]
        pending = {"id": attempt, "state": "recovery_pending"}
        assert cancelled["attempt"] == pending

        assert step(target, job, address, LEASE + 1, fault="abort_before_commit") == {
            "state": "aborted",
        }
        with restarted_client(target, admin_password) as client:
            assert job_status(client, job)["attempt"] == pending
        assert step(target, job, address, 2 * (LEASE + 1))["state"] == "resolved"
        with restarted_client(target, admin_password) as client:
            verified = job_status(client, job)
        assert verified["state"] == "cancelled"
        assert verified["attempt"] == {"id": attempt, "state": "succeeded"}
        assert step(target, job, address, 3 * (LEASE + 1))["state"] == "unavailable"
        assert fake.events == [
            ("write", job["target_id"], attempt),
            ("read", job["target_id"], attempt),
            ("read", job["target_id"], attempt),
        ]


@pytest.mark.known_bug(
    reason="Python has no durable admission, actor-scoped operation keys, or global Stop.",
    issue=ISSUE_EXECUTOR,
)
def test_admission_replay_and_stop_persist(target, admin_password):
    key = {"Idempotency-Key": "acceptance-key"}
    reason = "acceptance private Stop reason"
    payload = {"device_id": 123, "changes": {"ntp": "192.0.2.1", "dns": "192.0.2.2"}}

    with target.start() as manager, manager.client() as client:
        complete_setup(client, admin_password)
        login(client, "admin", admin_password)
        admitted = client.post("/api/config-jobs", json=payload, headers=key)
        assert admitted.status_code == 202
        job_id = admitted.json()["job_id"]
        site = client.post("/api/config-jobs", json={"site_id": 10, "stages": ["cpe", "ap"]})
        assert site.status_code == 202
        assert site.json()["job_id"]
        password = "acceptance-second-admin"
        created = client.post(
            "/api/users", json={"username": "second", "password": password, "role": "admin"}
        )
        assert created.status_code == 200
        login(client, "second", password)
        assert client.get("/api/config-jobs", headers=key).status_code == 404
        stopped = client.post("/api/config/stop", json={"reason": reason})
        assert stopped.status_code == 200
        first_stop = stopped.json()
        assert first_stop["actor"] == "second"
        assert first_stop["reason"] == reason
        assert first_stop["stopped_at"]

    with target.start() as manager, manager.client() as client:
        login(client, "admin", admin_password)
        assert client.get("/api/config/stop").json() == first_stop
        assert client.post("/api/config/stop", json={"reason": "replacement"}).json() == first_stop
        assert client.get("/api/config-jobs", headers=key).json() == {
            "job_id": job_id, "state": "held",
        }
        assert client.post("/api/config-jobs", json=payload, headers=key).status_code == 409
        assert client.post("/api/config/stop", json={"stopped": False}).json()["stopped"] is False
        reordered = {"changes": {"dns": "192.0.2.2", "ntp": "192.0.2.1"}, "device_id": "123"}
        replay = client.post("/api/config-jobs", json=reordered, headers=key)
        assert replay.status_code == 202
        assert replay.json()["job_id"] == job_id
        changed = {"device_id": "123", "changes": {"ntp": "192.0.2.3"}}
        assert client.post("/api/config-jobs", json=changed, headers=key).status_code == 409
        assert client.get(f"/api/config-jobs/{job_id}").json()["state"] == "held"

        rows = write_audit(client)
        assert any(row["action"] == "stop" and row["result"] == "cleared" for row in rows)
        audit_text = str(rows)
        assert reason not in audit_text
        assert all(value not in audit_text for value in payload["changes"].values())


@pytest.mark.known_bug(
    reason="Python has no configuration failure-hold API.",
    issue="https://github.com/sixtyops/manager/issues/1145",
)
def test_failure_hold_requires_admin_and_rejects_missing_id(manager, admin_password):
    hold_path = "/api/config/failure-hold"
    resolve = f"{hold_path}/1/resolve"
    operator_password = "acceptance-operator-password"
    with manager.client() as admin, manager.client() as operator:
        complete_setup(admin, admin_password)
        login(admin, "admin", admin_password)
        pending = admin.get(hold_path)
        assert pending.status_code == 200 and pending.json() is None
        created = admin.post("/api/users", json={
            "username": "operator", "password": operator_password, "role": "operator",
        })
        assert created.status_code == 200
        login(operator, "operator", operator_password)
        assert operator.get(hold_path).status_code == 403
        assert operator.post(resolve).status_code == 403
        assert admin.post(resolve).status_code == 404


@pytest.mark.known_bug(
    reason="Python does not serve POST /api/config-jobs.",
    issue=ISSUE_EXECUTOR,
)
def test_executor_cancel_roles_and_restart(target, admin_password):
    with target.start() as manager, manager.client() as admin, manager.client() as submitter:
        complete_setup(admin, admin_password)
        login(admin, "admin", admin_password)
        for username in ("submitter", "other"):
            created = admin.post("/api/users", json={
                "username": username, "password": admin_password, "role": "operator",
            })
            assert created.status_code == 200
        login(submitter, "submitter", admin_password)
        payload = {"device_id": "acceptance-device", "changes": {"ntp": "192.0.2.13"}}
        key = {"Idempotency-Key": "cancelled-intent"}
        first = submitter.post("/api/config-jobs", json=payload, headers=key)
        assert first.status_code == 202
        job_id = first.json()["job_id"]
        job = f"/api/config-jobs/{job_id}"
        assert submitter.get(job).json() == {"job_id": job_id, "state": "queued"}
        with manager.client() as other:
            login(other, "other", admin_password)
            assert other.post(f"{job}/cancel").status_code == 403

        for _ in range(2):
            assert submitter.post(f"{job}/cancel").status_code == 204
        second = submitter.post("/api/config-jobs", json=payload)
        assert second.status_code == 202
        assert admin.post(f"/api/config-jobs/{second.json()['job_id']}/cancel").status_code == 204

    with target.start() as manager, manager.client() as client:
        login(client, "submitter", admin_password)
        cancelled = {"job_id": job_id, "state": "cancelled"}
        assert client.get(job).json() == cancelled
        assert client.get("/api/config-jobs", headers=key).json() == cancelled
        replay = client.post("/api/config-jobs", json=payload, headers=key)
        assert replay.status_code == 202
        assert replay.json()["job_id"] == job_id
        assert client.get(job).json() == cancelled


@pytest.mark.known_bug(
    reason="Python does not serve POST /api/recovery/setup.",
    issue=ISSUE_EXECUTOR,
)
def test_executor_restore_discards_cancelled_and_queued_jobs(manager, admin_password):
    with manager.client() as client:
        complete_setup(client, admin_password)
        login(client, "admin", admin_password)
        setup = client.post("/api/recovery/setup", json={})
        assert setup.status_code == 201
        key = {"recovery_key": setup.json()["recovery_key"]}
        assert client.post("/api/recovery/verify", json=key).status_code == 200

        jobs = []
        for _ in range(2):
            response = client.post("/api/config-jobs", json={
                "device_id": "acceptance-device", "changes": {"ntp": "192.0.2.13"},
            })
            assert response.status_code == 202
            jobs.append(f"/api/config-jobs/{response.json()['job_id']}")
        assert client.post(f"{jobs[0]}/cancel").status_code == 204
        backup = client.post("/api/backups", json={})
        assert backup.status_code == 201
        restore = client.post("/api/recovery/restore", json={
            "backup_id": backup.json()["backup_id"], **key,
        })
        assert restore.status_code == 200

        login(client, "admin", admin_password)
        for job in jobs:
            assert client.get(job).status_code == 404
