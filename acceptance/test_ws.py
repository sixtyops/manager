import json

import pytest
from websockets.exceptions import ConnectionClosed, InvalidStatus
from websockets.sync.client import connect

from .auth import complete_setup, login
from .test_inventory import verify_inventory_recovery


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
        assert topology["sites"] == []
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
        cookie = "; ".join(f"{key}={value}" for key, value in client.cookies.items())
        headers = {"Cookie": cookie}

        with connect(_ws_url(manager), additional_headers=headers, open_timeout=3) as ws:
            assert json.loads(ws.recv(timeout=3))["type"] == "topology_update"
            response = client.post(
                "/api/config-jobs",
                json={"site_id": "acceptance-site", "stages": ["ap"]},
            )
            assert response.status_code == 202
            event = {
                "type": "job_started",
                "job_id": response.json()["job_id"],
                "device_count": 0,
                "firmware_names": [],
                "ap_cpe_map": {},
                "device_roles": {},
                "device_parent": {},
                "bank_mode": "single",
            }
            assert json.loads(ws.recv(timeout=3)) == event

        with connect(_ws_url(manager), additional_headers=headers, open_timeout=3) as ws:
            assert json.loads(ws.recv(timeout=3))["type"] == "topology_update"
            assert json.loads(ws.recv(timeout=3)) == event


def test_connect_rejects_unauthenticated_client(manager):
    try:
        with connect(_ws_url(manager), open_timeout=3) as ws:
            ws.recv(timeout=3)
    except Exception as error:
        assert "HTTP 403" in str(error)
    else:
        raise AssertionError("Unauthenticated WebSocket connection was accepted")


def test_rust_topology_changes_reach_viewer_and_operator(
    target, manager, admin_client, admin_password,
):
    if target.name != "rust":
        pytest.skip("This contract checks Rust topology events.")

    verify_inventory_recovery(admin_client)
    site = admin_client.post("/api/sites", json={"name": "WebSocket site"})
    assert site.status_code == 200
    fields = {
        "site_id": site.json()["id"],
        "ip": "192.0.2.31",
        "vendor": "tachyon",
        "model": "test",
        "role": "ap",
        "username": "synthetic-event-user",
        "password": "synthetic-event-password",
    }
    for role in ("viewer", "operator"):
        assert admin_client.post("/api/users", json={
            "username": role, "role": role, "password": admin_password,
        }).status_code == 200

    with manager.client() as viewer, manager.client() as operator:
        login(viewer, "viewer", admin_password)
        login(operator, "operator", admin_password)
        viewer_headers = {"Cookie": f"session_id={viewer.cookies['session_id']}"}
        operator_headers = {"Cookie": f"session_id={operator.cookies['session_id']}"}
        with (
            connect(_ws_url(manager), additional_headers=viewer_headers, open_timeout=3) as view,
            connect(_ws_url(manager), additional_headers=operator_headers, open_timeout=3) as edit,
        ):
            for ws in (view, edit):
                assert json.loads(ws.recv(timeout=3))["type"] == "topology_update"

            added = operator.post("/api/devices", json=fields)
            assert added.status_code == 200
            device_id = added.json()["id"]
            for ws in (view, edit):
                raw = ws.recv(timeout=3)
                assert fields["username"] not in raw
                assert fields["password"] not in raw
                topology = json.loads(raw)
                assert topology == {
                    "type": "topology.changed", "device_id": device_id,
                    "parent_id": None, "site_id": fields["site_id"], "at": topology["at"],
                }
                assert topology["at"].endswith("Z")
                status = json.loads(ws.recv(timeout=3))
                assert status == {
                    "type": "status.changed", "device_id": device_id,
                    "status": "unknown", "last_seen_at": None, "at": topology["at"],
                }


        with connect(_ws_url(manager), additional_headers=viewer_headers, open_timeout=3) as ws:
            raw = ws.recv(timeout=3)
            assert fields["username"] not in raw
            assert fields["password"] not in raw
            current = json.loads(raw)
            assert current["type"] == "topology_update"
            device, = current["topology"]["sites"][0]["aps"]
            assert device["id"] == device_id
            assert device["status"] == "unknown"


def test_rust_ws_origin_and_logout(target, manager, admin_client):
    if target.name != "rust":
        pytest.skip("This contract checks Rust WebSocket session enforcement.")

    headers = {"Cookie": f"session_id={admin_client.cookies['session_id']}"}
    with pytest.raises(InvalidStatus) as error:
        with connect(_ws_url(manager), origin="https://foreign.invalid",
                     additional_headers=headers, open_timeout=3):
            pass
    assert error.value.response.status_code == 403

    with connect(_ws_url(manager), origin=manager.url,
                 additional_headers=headers, open_timeout=3) as ws:
        assert json.loads(ws.recv(timeout=3))["type"] == "topology_update"
        response = admin_client.post("/logout")
        assert response.status_code == 303
        with pytest.raises(ConnectionClosed):
            ws.recv(timeout=3)

    with pytest.raises(InvalidStatus) as error:
        with connect(_ws_url(manager), origin=manager.url,
                     additional_headers=headers, open_timeout=3):
            pass
    assert error.value.response.status_code == 403
