"""Black-box contracts for the common write executor and global Stop."""

import pytest

from acceptance.auth import complete_setup, login

ISSUE_EXECUTOR = "https://github.com/sixtyops/manager/issues/1073"
ISSUE_STOP = "https://github.com/sixtyops/manager/issues/1074"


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
        audit = client.get("/api/audit")
        assert audit.status_code == 200
        rows = audit.json()["items"]
        assert all({"action", "result", "actor"} <= row.keys() for row in rows)
        assert any(
            row["action"] == "stop"
            and row["result"] == "accepted"
            and row["actor"]
            for row in rows
        )
        assert any(
            row["action"] == "write"
            and row["result"] == "refused"
            and row["actor"]
            for row in rows
        )
        assert any(
            row["action"] == "write"
            and row["result"] == "result"
            and row["actor"]
            for row in rows
        )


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

    barrier = Barrier(2)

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
    if admitted.status_code == 202:
        assert admitted.json()["job_id"]
        with manager.client() as client:
            login(client, "admin", admin_password)
            state = client.get("/api/config/stop")
            audit = client.get("/api/audit")
        assert state.status_code == 200 and state.json()["stopped"] is True
        assert audit.status_code == 200
        assert any(
            row["action"] == "write" and row["result"] == "refused"
            for row in audit.json()["items"]
        )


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
