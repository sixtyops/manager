import json

import pytest
from websockets.sync.client import connect

from .auth import complete_setup, login


def _ws_url(manager):
    return manager.url.replace("http://", "ws://", 1) + "/ws"


def test_connect_sends_topology(manager, admin_password):
    with manager.client() as client:
        complete_setup(client, admin_password)
        login(client, "admin", admin_password)
        cookie = "; ".join(f"{key}={value}" for key, value in client.cookies.items())

    with connect(_ws_url(manager), additional_headers={"Cookie": cookie}, open_timeout=3) as ws:
        event = json.loads(ws.recv(timeout=3))
        assert event["type"] == "topology_update"
        topology = event["topology"]
        assert isinstance(topology["sites"], list)
        assert isinstance(topology["total_aps"], int)
        assert topology["total_aps"] == 0
        assert isinstance(topology["total_cpes"], int)
        assert topology["total_cpes"] == 0
        assert isinstance(topology["total_switches"], int)
        assert topology["total_switches"] == 0
        assert isinstance(topology["overall_health"], dict)
        assert isinstance(topology["climate"], (dict, type(None)))
        assert isinstance(topology["last_updated"], str)


@pytest.mark.known_bug(
    reason="Python has no public API that seeds an active in-memory update job.",
    issue="https://github.com/sixtyops/manager/issues/1096",
)
def test_active_job_event(manager, admin_password):
    with manager.client() as client:
        complete_setup(client, admin_password)
        login(client, "admin", admin_password)
        response = client.post(
            "/api/config-jobs",
            json={"site_id": "acceptance-site", "stages": ["ap"]},
        )
        assert response.status_code == 202

    with connect(_ws_url(manager), additional_headers={"Cookie": "; ".join(
        f"{key}={value}" for key, value in client.cookies.items()
    )}, open_timeout=3) as ws:
        events = [json.loads(ws.recv(timeout=3)) for _ in range(2)]
        event = next(item for item in events if item["type"] == "job_started")
        assert event == {
            "type": "job_started",
            "job_id": response.json()["job_id"],
            "device_count": 0,
            "firmware_names": [],
            "ap_cpe_map": {},
            "device_roles": {},
            "device_parent": {},
            "bank_mode": "single",
        }


def test_connect_rejects_unauthenticated_client(manager):
    try:
        with connect(_ws_url(manager), open_timeout=3) as ws:
            ws.recv(timeout=3)
    except Exception as error:
        assert "HTTP 403" in str(error)
    else:
        raise AssertionError("Unauthenticated WebSocket connection was accepted")
