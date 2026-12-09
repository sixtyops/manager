"""Black-box contracts for the common write executor and global Stop."""

import json
import sqlite3
from contextlib import closing

import pytest

from acceptance.auth import complete_setup, login

ISSUE_EXECUTOR = "https://github.com/sixtyops/manager/issues/1073"
ISSUE_STOP = "https://github.com/sixtyops/manager/issues/1074"


def write_audit(manager):
    with closing(sqlite3.connect(f"{manager.db_path.as_uri()}?mode=ro", uri=True)) as db:
        return [
            (action, target, actor, json.loads(detail))
            for action, target, actor, detail in db.execute(
                "SELECT action, target, actor, detail_json FROM audit_events "
                "WHERE action IN ('stop', 'write') ORDER BY id"
            )
        ]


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
        assert write_audit(restarted) == [
            ("stop", None, "admin", {"result": "accepted"}),
            ("write", None, "admin", {"result": "refused"}),
            ("write", None, "admin", {"result": "result", "write_performed": False}),
        ]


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
            assert ("write", str(job_id), "admin", {"result": "refused"}) in write_audit(manager)
        refused = client.post(
            "/api/config-jobs", json={"device_id": "later", "changes": {"ntp": "192.0.2.4"}}
        )
        assert refused.status_code == 409


@pytest.mark.skip(reason="Pending T2 fake-device hook accept_write_then_disconnect in #1095.")
@pytest.mark.known_bug(
    reason="Python does not record a disconnect after an accepted device write.",
    issue=ISSUE_EXECUTOR,
)
def test_disconnect_after_accepted_write(manager, admin_password):
    raise NotImplementedError("Requires the accept_write_then_disconnect fake-device hook from #1095.")


@pytest.mark.skip(reason="Pending T2 fake-device hook accept_write_then_disconnect in #1095.")
@pytest.mark.known_bug(
    reason="Python does not recover an uncertain accepted device write.",
    issue="https://github.com/sixtyops/manager/issues/1075",
)
def test_recover_uncertain_write(manager, admin_password):
    raise NotImplementedError("Requires the accept_write_then_disconnect fake-device hook from #1095.")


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
        site_job_id = site.json()["job_id"]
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
        with closing(sqlite3.connect(f"{manager.db_path.as_uri()}?mode=ro", uri=True)) as db:
            intents = {
                row_id: json.loads(intent)
                for row_id, intent in db.execute(
                    "SELECT job_id, intent_json FROM config_job_admission WHERE job_id IN (?, ?)",
                    (job_id, site_job_id),
                )
            }
        assert intents == {
            job_id: {**payload, "device_id": "123"},
            site_job_id: {"site_id": "10", "stages": ["cpe", "ap"]},
        }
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

        for _, _, _, detail in write_audit(manager):
            assert detail in (
                {"result": "accepted"},
                {"result": "refused"},
                {"result": "result", "write_performed": False},
                {"result": "cleared"},
            )
