import json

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
        assert topology["total_aps"] >= 0


def test_connect_rejects_unauthenticated_client(manager):
    try:
        with connect(_ws_url(manager), open_timeout=3) as ws:
            ws.recv(timeout=3)
    except Exception as error:
        assert "HTTP 403" in str(error)
    else:
        raise AssertionError("Unauthenticated WebSocket connection was accepted")
