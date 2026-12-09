"""Check write admission after Stop while the full fleet is polling."""

import os
import sys
from concurrent.futures import ThreadPoolExecutor

import pytest

from acceptance.auth import complete_setup, login
from acceptance.fakes import serve_fake_devices

from .measure import record
from .workload import Fleet, json_response

pytestmark = [
    pytest.mark.skipif(os.environ.get("ACCEPTANCE_LOAD") != "1", reason="Opt-in Linux load stage"),
    pytest.mark.skipif(sys.platform != "linux", reason="Requires Linux loopback and procfs"),
    pytest.mark.timeout(360),
]

STOP_ISSUE = "https://github.com/sixtyops/manager/issues/1074"
AUDIT_LIMIT = 100


class StopUnavailable(Exception):
    pass


def check_refusals(manager, client, fleet, targets, *, phase):
    def submit(device_id):
        with manager.client(cookies=client.cookies) as worker:
            return worker.post(
                "/api/config-jobs",
                json={"device_id": device_id, "changes": {"ntp": "192.0.2.1"}},
                timeout=20,
            ).status_code

    with ThreadPoolExecutor(max_workers=8) as pool:
        responses = list(pool.map(submit, targets))

    rows = json_response(client.get("/api/audit", params={"limit": AUDIT_LIMIT}, timeout=20))["items"]
    audit_ids = [row["id"] for row in rows]
    assert audit_ids == sorted(set(audit_ids), reverse=True), "Audit must return the newest rows first"
    stop, = [row for row in rows if row["action"] == "stop"
             and row["result"] == "accepted" and row["actor"] == "admin"]
    writes = [row for row in rows if row["id"] > stop["id"] and row["action"] == "write"]
    permits = [row for row in writes if row["result"] != "refused"]
    record({
        "devices": len(fleet.ips),
        "stop_phase": phase,
        "write_attempts_after_stop": len(responses),
        "new_write_permits_after_stop": len(permits),
        "device_writes": fleet.device_writes,
    })
    assert responses == [409] * len(targets)
    assert not permits
    assert fleet.device_writes == 0
    assert all(row["actor"] == "admin" for row in writes)
    return stop["id"], sorted(str(row["target"]) for row in writes)


@pytest.mark.known_bug(
    reason="Python has no global config Stop or write-permit audit API.",
    issue=STOP_ISSUE,
    raises=StopUnavailable,
)
def test_no_new_write_permits_after_stop(target, admin_password):
    fleet = Fleet(2_000)
    reason = "Load gate Stop"
    with serve_fake_devices(fleet.handlers()):
        with target.start(fake_device_ips=fleet.ips) as manager, manager.client() as client:
            complete_setup(client, admin_password)
            login(client, "admin", admin_password)
            fleet.seed(client, target_name=target.name)
            assert fleet.health_started.wait(30), "Fleet did not start polling before Stop"
            stopped = client.post("/api/config/stop", json={"reason": reason}, timeout=20)
            if stopped.status_code == 404:
                record({"devices": len(fleet.ips), "stop_http": stopped.status_code,
                        "new_write_permits_after_stop": None})
                raise StopUnavailable
            assert json_response(stopped)["stopped"] is True
            aps = json_response(client.get("/api/aps", timeout=20))["aps"]
            assert {ap["ip"] for ap in aps} == fleet.ip_set
            targets = [str(ap["id"]) for ap in aps[:32]]
            assert len(set(targets)) == 32
            stop_id, refusals = check_refusals(manager, client, fleet, targets[:16], phase="before_restart")
            assert refusals == sorted(targets[:16])

        fleet.health_started.clear()
        with target.start(fake_device_ips=fleet.ips) as manager, manager.client() as client:
            login(client, "admin", admin_password)
            state = json_response(client.get("/api/config/stop", timeout=20))
            assert state["stopped"] is True
            assert state["reason"] == reason
            assert fleet.health_started.wait(30), "Fleet did not resume polling after restart"

            restarted_stop_id, refusals = check_refusals(
                manager, client, fleet, targets[16:], phase="after_restart",
            )
            assert restarted_stop_id == stop_id
            assert refusals == sorted(targets)
