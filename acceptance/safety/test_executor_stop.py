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


@pytest.mark.timeout(120)
@pytest.mark.parametrize("scenario", ["verified", "collateral-change", "already-set"])
@pytest.mark.known_bug(
    reason="Python returns HTTP 404 from POST /api/config-jobs/preview.",
    issue=ISSUE_EXECUTOR,
    raises=ConfigQueueUnavailable,
)
def test_tachyon_ntp_write_uses_the_common_executor(target, admin_password, tmp_path, scenario):
    from copy import deepcopy
    from dataclasses import replace
    from datetime import UTC, datetime
    import json
    import os
    import shlex
    import subprocess

    from acceptance.fakes.tachyon import FakeTachyonConfig, _capture
    from acceptance.safety.arming import arm_job
    from acceptance.safety.queue_claim import create_site
    from acceptance.target import REPO
    from acceptance.test_inventory import verify_inventory_recovery
    from acceptance.test_vendor_reads import _device, _device_tls

    before = _capture("management_zone_dhcp") | {
        "system": {"users": [{"username": "fake-admin", "password_hash": "synthetic-marker"}]},
        "services": {
            "snmp": {"enabled": False},
            "ntp": {"enabled": True, "servers": ["time.old.example", "time.backup.example"]},
        },
        "unknown": {"unchanged": 7},
    }
    collateral = scenario == "collateral-change"
    no_write = scenario == "already-set"
    if no_write:
        before["services"]["ntp"]["servers"][0] = "time.new.example"
    desired = deepcopy(before)
    desired["services"]["ntp"]["servers"][0] = "time.new.example"
    fake = FakeTachyonConfig(before, "acceptance-ntp-1", [], collateral_change=collateral)
    hour = datetime.now(UTC).hour
    start_hour, end_hour = (hour - 1) % 24, (hour + 2) % 24
    draft = {
        "apply_method": "read-modify-write",
        "standard": {"ntp": "time.new.example"},
    }

    def ntp_probe():
        command = shlex.split(os.environ.get("ACCEPTANCE_TACHYON_NTP_COMMAND", ""))
        if not command:
            subprocess.run(
                ["cargo", "build", "--locked", "--example", "tachyon_ntp_probe"],
                cwd=REPO / "rust", check=True, timeout=300,
            )
            cargo_target = os.environ.get("CARGO_TARGET_DIR", "target")
            executable = REPO / "rust" / cargo_target / "debug" / "examples" / "tachyon_ntp_probe"
            command = [str(executable)]
        probe = replace(target, start_command=command + ["--serve"])
        return probe, command

    probe, command = ntp_probe() if target.name == "rust" else (target, None)
    with probe.start() as manager, manager.client() as client:
        complete_setup(client, admin_password)
        login(client, "admin", admin_password)
        if client.post("/api/config-jobs/preview", json={}).status_code == 404:
            raise ConfigQueueUnavailable("Python has no configuration preview API.")
        verify_inventory_recovery(client)
        site = create_site(client, "Loopback NTP")
        credentials = {"username": "loopback-admin", "password": "synthetic-loopback-password"}
        registered = client.post("/api/devices", json=credentials | {
            "site_id": site, "ip": "127.0.0.1", "role": "ap",
            "vendor": "tachyon", "model": "TNA-301",
        })
        assert registered.status_code == 200
        device = registered.json()["id"]
        session = client.cookies["session_id"]
        manager_origin = manager.url
        draft["scope"] = {"level": "ap", "id": str(device)}
        assert client.put("/api/settings", json={
            "schedule_enabled": "true", "timezone": "UTC",
            "schedule_days": "mon,tue,wed,thu,fri,sat,sun",
            "schedule_start_hour": str(start_hour), "schedule_end_hour": str(end_hour),
            "firmware_window_ramp_minutes": "[120]",
        }).status_code == 200

    if command is None:
        probe, command = ntp_probe()
    context, pin = _device_tls(tmp_path / "ntp", ca="FALSE")

    with _device(context, fake.handler()) as address:
        inputs = credentials | {
            "database": str(target.db_path), "target_id": device, "site_id": site,
            "fake": address, "pin": pin, "origin": manager_origin,
            "start_hour": start_hour, "end_hour": end_hour,
        }

        def run_probe(**extra):
            result = subprocess.run(
                command, input=json.dumps(inputs | extra),
                text=True, capture_output=True, timeout=15,
            )
            if result.returncode:
                pytest.fail(result.stderr.replace(credentials["password"], "[redacted]"), pytrace=False)
            return json.loads(result.stdout)

        observation = run_probe(cookie=f"session_id={session}")
        assert observation["state"] == "observed"
        serial = observation["serial"]

        def approve(key):
            with restarted_client(probe, admin_password) as client:
                preview = client.post("/api/config-jobs/preview", json=draft)
                assert preview.status_code == 200
                assert preview.json()["change_class"] == "Safe"
                approval = client.post("/api/config-jobs/approve",
                                       headers={"Idempotency-Key": key},
                                       json={"draft": draft, "proof": preview.json()["proof"]})
                assert approval.status_code == 202
                job_id = approval.json()["job_id"]
            with restarted_client(target, admin_password) as client:
                arm_job(client, target.db_path, job_id, datetime.now(UTC).date().isoformat())
            return job_id

        with restarted_client(target, admin_password) as client:
            held = client.post("/api/config-jobs/preview", json=draft)
            assert held.status_code == 200
            assert held.json()["change_class"] == "Unknown"
            assert held.json()["targets"][0]["firmware"] == fake.firmware

        if scenario == "verified":
            stale = approve("tachyon-ntp-freshness-boundary")
            result = run_probe(job_id=stale, serial=serial,
                               freshness_deadline_ms=(observation["observed_at"] + 180) * 1000)
            assert result == {"verified": False}
            assert fake.events == [("read", before)]
            fake.events.clear()
            with restarted_client(target, admin_password) as client:
                assert job_status(client, {"job_id": stale}) == {"job_id": stale, "state": "held"}
                assert client.get("/api/configs/127.0.0.1").json() == {"history": []}

        job_id = approve("tachyon-ntp")
        assert run_probe(job_id=job_id, serial=serial) == {"verified": not collateral}

    readback = desired | {"extra": "unexpected"} if collateral else desired
    expected_events = [("read", before), ("read", readback)]
    if not no_write:
        expected_events[1:1] = [("dry_run", desired), ("read", before), ("write", desired)]
    assert fake.events == expected_events
    with restarted_client(target, admin_password) as client:
        status = job_status(client, {"job_id": job_id})
        attempt = status["attempt"]
        if collateral:
            assert status["state"] == "dispatching"
            assert attempt["state"] == "recovery_pending"
            assert "pre_push" in attempt and "post_push" not in attempt
            assert client.delete(f"/api/devices/{device}").status_code == 409
            assert job_status(client, {"job_id": job_id}) == status
            return
        assert status["state"] == "done"
        assert attempt["state"] == "succeeded"
        for role, expected in (("pre_push", before), ("post_push", desired)):
            snapshot = client.get(f"/api/configs/127.0.0.1/snapshot/{attempt[role]['id']}")
            assert snapshot.status_code == 200
            config = snapshot.json()["config_json"]
            assert config["system"]["users"][0]["password_hash"] == "[redacted]"
            assert config["services"]["ntp"]["servers"][0] == expected["services"]["ntp"]["servers"][0]
        audit = write_audit(client)
        rows = [row for row in audit if row.get("attempt_id") == attempt["id"]]
        assert [(row["job_id"], row["result"]) for row in rows] == [
            (job_id, "result"), (job_id, "started"),
        ]
        if no_write:
            assert rows[0]["write_performed"] is False
            assert attempt["pre_push"]["id"] == attempt["post_push"]["id"]
        assert client.delete(f"/api/devices/{device}").status_code == 200
        assert client.get("/api/configs/127.0.0.1").json() == {"history": []}
        assert job_status(client, {"job_id": job_id})["attempt"] == {
            "id": attempt["id"], "state": "succeeded",
        }
        assert [row for row in write_audit(client) if row.get("attempt_id") == attempt["id"]] == rows


    if scenario == "verified":
        subprocess.run(
            ["cargo", "build", "--locked", "--example", "tachyon_ntp_bench"],
            cwd=REPO / "rust", check=True, timeout=300,
        )
        cargo_target = os.environ.get("CARGO_TARGET_DIR", "target")
        command = [str(REPO / "rust" / cargo_target / "debug" / "examples" / "tachyon_ntp_bench")]
        for interruption in (
            "lost-readback", "restore-claim", "recover-to",
            "refused-dry-run", "refused-dry-run-lost-readback",
            "lost-dry-run-reply", "queued-504",
        ):
            directory = tmp_path / interruption
            directory.mkdir()
            assert_bench_restores_ntp(command, directory, before, desired, serial, credentials, interruption)


def assert_bench_restores_ntp(command, tmp_path, before, desired, serial, credentials, interruption):
    from contextlib import closing
    from datetime import UTC, datetime
    import json
    import os
    import sqlite3
    import subprocess
    from threading import Event

    from acceptance.fakes.tachyon import FakeTachyonConfig
    from acceptance.test_vendor_reads import _device, _device_tls

    recover_attempt = interruption == "lost-readback"
    recover_to = interruption == "recover-to"
    lose_reply = interruption == "lost-dry-run-reply"
    queued_504 = interruption == "queued-504"
    refused_readback_lost = interruption == "refused-dry-run-lost-readback"
    refuse = interruption == "refused-dry-run" or refused_readback_lost
    fake = FakeTachyonConfig(
        desired if recover_to else before, "acceptance-ntp-1", [],
        apply_dry_run=recover_attempt or recover_to,
        refuse_dry_run=recover_attempt or refuse,
    )
    restore_claimed = Event()
    readback_blocked = Event()
    config_posts = []
    pending_configs = []
    stale_fence = Event()

    class Handler(fake.handler()):
        def do_POST(self):
            if self.path.startswith("/cgi.lua/config"):
                config_posts.append(self.path)
                with closing(sqlite3.connect(workspace / "data/manager.db")) as db:
                    assert db.execute(
                        "SELECT count(*) FROM config_write_attempts WHERE outcome IS NULL"
                    ).fetchone() == (1,)
                if (recover_attempt or refused_readback_lost) and ("dry_run", desired) not in fake.events:
                    readback_blocked.set()
                if (lose_reply or queued_504) and self.path == "/cgi.lua/config?dry_run=true":
                    payload = json.loads(self.rfile.read(int(self.headers["Content-Length"])))
                    pending_configs.append(payload)
                    if queued_504:
                        return self.send_error(504)
                    self.close_connection = True
                    return
            super().do_POST()

        def do_GET(self):
            if stale_fence.is_set() and self.path == "/cgi.lua/config":
                stale_fence.clear()
                with closing(sqlite3.connect(workspace / "data/manager.db")) as db, db:
                    db.execute("UPDATE queue_site_leases SET generation = generation + 1")
            if readback_blocked.is_set() and self.path == "/cgi.lua/config":
                fake.events.append(("lost_readback", None))
                return self.send_error(503)
            if (interruption == "restore-claim" and not restore_claimed.is_set()
                    and self.path == "/cgi.lua/config"
                    and fake.events.count(("read", desired)) == 2):
                restore_claimed.set()
                self.connection.settimeout(5)
                self.rfile.read(1)
                return
            super().do_GET()

    context, pin = _device_tls(tmp_path / "bench-tls", ca="FALSE")
    access_file = tmp_path.resolve() / "access"
    private_input = tmp_path / "bench-input.json"
    ip = "127.0.0.1"
    name = "ntp-resume"
    reservation = f"AP IP: {ip}\nAP serial: {serial}\nAP owner reservation: {ip} {serial} {name}\n"

    workspace = tmp_path / "workspace"
    with _device(context, Handler) as address:
        hour = datetime.now(UTC).hour
        private_input.touch(mode=0o600)
        private_input.write_text(json.dumps(credentials | {
            "workspace": str(workspace), "run_name": name,
            "access_file": str(access_file), "address": address, "pin": pin,
            "model": "TNA-301", "firmware": fake.firmware, "serial": serial,
            "manager_password": "synthetic-manager-password",
            "server": "time.old.example" if recover_to else "time.new.example",
            "start_hour": (hour - 1) % 24,
            "end_hour": (hour + 2) % 24,
        }))

        def bench(*args):
            return subprocess.run(
                command + list(args), input=f"{private_input}\n",
                text=True, capture_output=True, timeout=45,
            )

        access_file.touch(mode=0o600)
        access_file.write_text(reservation.replace(name, "different-run"))
        assert bench().returncode == 1
        assert not workspace.exists()
        assert fake.events == []

        access_file.write_text(reservation)
        if lose_reply or queued_504 or refuse:
            failed = bench()
            assert failed.returncode == 1
            if refused_readback_lost:
                assert fake.events[-4:] == [("dry_run", desired)] + [("lost_readback", None)] * 3
                readback_blocked.clear()
            else:
                assert fake.events[-1] == ("read", before)
                error = "Transport" if lose_reply else "InvalidResponse"
                assert f"dry run ({error})" in failed.stderr
            if lose_reply or queued_504:
                assert pending_configs == [desired]

            def open_attempt():
                with closing(sqlite3.connect(workspace / "data/manager.db")) as db:
                    [(attempt, ap_id, outcome, dispatch_id)] = db.execute(
                        "SELECT w.id, w.ap_id, w.outcome, a.dispatch_audit_id "
                        "FROM config_write_attempts w JOIN config_job_admission a ON a.job_id = w.job_id"
                    ).fetchall()
                assert ap_id is not None and outcome is None and dispatch_id == attempt
                return attempt, ap_id

            reserved = open_attempt()
            events_before_resume = len(fake.events)
            resumed = bench("--resume")
            assert resumed.returncode == 1
            assert "reconcile write attempt by readback (Other)" in resumed.stderr
            assert open_attempt() == reserved
            assert fake.events[events_before_resume:] == [("read", before)]
            assert config_posts == ["/cgi.lua/config?dry_run=true"]
            if lose_reply or queued_504:
                assert pending_configs == [desired]
                if queued_504:
                    return
                pending_configs.clear()

            def audit_count():
                with closing(sqlite3.connect(workspace / "data/manager.db")) as db:
                    return db.execute("SELECT count(*) FROM audit_events").fetchone()[0]

            audit_before_release = audit_count()

            def release_audit():
                with closing(sqlite3.connect(workspace / "data/manager.db")) as db:
                    return db.execute(
                        "SELECT actor, json_extract(detail_json, '$.attempt_id'),"
                        " json_extract(detail_json, '$.reason') FROM audit_events"
                        " WHERE json_extract(detail_json, '$.outcome') = 'no_effect'"
                    ).fetchall()

            if refuse and not refused_readback_lost:
                with closing(sqlite3.connect(workspace / "data/manager.db")) as db, db:
                    db.execute(
                        "UPDATE queue_site_leases SET job_id = (SELECT job_id FROM config_write_attempts),"
                        " owner = 'fixture-dispatch', expires_at = ?",
                        (int(datetime.now(UTC).timestamp() * 1000) + 30_000,),
                    )
                active = bench("--release-no-effect")
                assert active.returncode == 1 and "still has an active lease" in active.stderr
                assert open_attempt() == reserved and release_audit() == []
                with closing(sqlite3.connect(workspace / "data/manager.db")) as db, db:
                    db.execute("UPDATE queue_site_leases SET expires_at = 1")

                stale_fence.set()
                stale = bench("--release-no-effect")
                assert stale.returncode == 1 and "its fence changed" in stale.stderr
                assert not stale_fence.is_set()
                assert open_attempt() == reserved and release_audit() == []

                fake.config = before | {"unrelated": {"changed": True}}
                mismatch = bench("--release-no-effect")
                assert mismatch.returncode == 1 and "differs from the attempt baseline" in mismatch.stderr
                assert open_attempt() == reserved and release_audit() == []
                fake.config = before

            released = bench("--release-no-effect")
            assert released.returncode == 0, released.stdout + released.stderr
            with closing(sqlite3.connect(workspace / "data/manager.db")) as db:
                assert db.execute("SELECT id, outcome FROM config_write_attempts").fetchall() == [
                    (reserved[0], "no_effect"),
                ]
                assert db.execute("SELECT job_id FROM queue_site_leases").fetchall() == [(None,)]
            assert bench("--release-no-effect").returncode == 1
            assert audit_count() == audit_before_release + 1
            assert release_audit() == [
                (f"uid:{os.geteuid()}", reserved[0], "operator_confirmed_no_pending_work_and_baseline_match"),
            ]
            assert config_posts == ["/cgi.lua/config?dry_run=true"]
            return
        if recover_to:
            assert bench("--recover-to", "time.other.example").returncode == 1
            assert not workspace.exists()
            recovered = bench("--recover-to", "time.old.example")
            assert recovered.returncode == 0, recovered.stdout + recovered.stderr
            assert "The AP applied the config during the dry run." in recovered.stdout
            assert fake.events[-3:] == [("dry_run", before), ("read", before), ("read", before)]
            with closing(sqlite3.connect(workspace / "data/manager.db")) as db:
                assert db.execute(
                    "SELECT w.outcome FROM config_write_attempts w JOIN audit_events a ON a.id = w.id"
                ).fetchall() == [("succeeded",)]
            count = len(fake.events)
            assert bench("--resume").returncode == 0
            assert fake.events[count:] == [("read", before), ("read", before)]
            return
        if recover_attempt:
            interrupted = bench()
            assert interrupted.returncode == 1
            assert f"'{private_input}' | cargo run --locked --example tachyon_ntp_bench -- --resume" in interrupted.stderr
            assert fake.events[-4:] == [("dry_run", desired)] + [("lost_readback", None)] * 3
            readback_blocked.clear()
            fake.refuse_dry_run = False
            with closing(sqlite3.connect(workspace / "data/manager.db")) as db:
                [(attempt, outcome)] = db.execute("SELECT id, outcome FROM config_write_attempts")
                assert outcome is None
        else:
            with subprocess.Popen(command, stdin=subprocess.PIPE, text=True) as process:
                try:
                    process.stdin.write(f"{private_input}\n")
                    process.stdin.flush()
                    assert restore_claimed.wait(timeout=10)
                finally:
                    process.kill()
                    process.wait(timeout=5)
            # Rust test expired_restore_claim_requires_cancellation_before_refresh_and_replacement covers this timing regression.
        assert fake.config == desired

        resumed = bench("--resume")
        assert resumed.returncode == 0, resumed.stdout + resumed.stderr
        if recover_attempt:
            assert "Reconciled the open attempt" in resumed.stdout
            assert fake.events[-3:] == [
                ("dry_run", before), ("read", before), ("read", before),
            ]
            with closing(sqlite3.connect(workspace / "data/manager.db")) as db:
                assert db.execute(
                    "SELECT outcome FROM config_write_attempts WHERE id = ?", (attempt,)
                ).fetchone() == ("succeeded",)
        assert fake.config == before
        count = len(fake.events)
        confirmed = bench("--resume")
        assert confirmed.returncode == 0, confirmed.stdout + confirmed.stderr
        if recover_attempt:
            assert fake.events[count:] == [("read", before)]
