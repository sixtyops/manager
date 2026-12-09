from contextlib import nullcontext
from dataclasses import replace
from hashlib import sha256
import json

import httpx
import pytest

from ..auth import complete_setup, login
from ..fakes import FakeTachyon, serve_fake_devices
from . import stage

FAKE_IP = "127.0.0.1"
DEV_SERIAL = "offline-dev-serial"
SYSTEM = "/cgi.lua/status?type=system"
CONFIG = "/cgi.lua/config"


def recording_handler(serial, requests):
    handler = FakeTachyon(FAKE_IP).handler()
    system_route = ("/cgi.lua/status", "system")
    reply = json.loads(handler.replies[system_route])
    reply["system"]["serial"] = serial
    handler.replies[system_route] = json.dumps(reply).encode()

    class RecordingTachyon(handler):
        def parse_request(self):
            parsed = super().parse_request()
            if parsed:
                requests.append((self.command, self.path))
            return parsed

    return RecordingTachyon


class LocalManagerSession:
    def __init__(self, client):
        self.client = client

    def json(self, method, path):
        response = self.client.request(method, path)
        # The isolated run starts no jobs. Remove this fallback when #1048 lands.
        if method == "GET" and path == "/api/active-jobs" and response.status_code == 404:
            return {"jobs": []}
        return response.raise_for_status().json()


class LoopbackBench:
    def __init__(self, client):
        self.client = client
        self.write_statuses = []

    def has_lock(self, path):
        return path == stage.LOCK_PATH

    def ready(self):
        return True

    def idle(self):
        return True

    def get(self, path):
        return self.client.get(path).raise_for_status().json()

    def approved(self, device):
        return (device == stage.Device(FAKE_IP, "ap")
                and self.get(SYSTEM)["system"]["serial"] == DEV_SERIAL)

    def read(self, device, *, deadline):
        assert device == stage.Device(FAKE_IP, "ap")
        serial = self.get(SYSTEM)["system"]["serial"]
        banks = self.get("/cgi.lua/bootbank")
        bank_versions = tuple(
            bank["firmux"] for bank in sorted(banks.values(), key=lambda bank: bank["bootbank"])
        )
        config = self.get(CONFIG)
        config_bytes = json.dumps(config, sort_keys=True, separators=(",", ":")).encode()
        return stage.State(
            serial, sha256(config_bytes).hexdigest(), banks["active"]["bootbank"],
            bank_versions, frozenset(),
        )

    def expected_states(self, device, original, snapshot_id, *, deadline):
        configured = replace(original, config_hash="offline-config-change")
        upgraded = replace(original, active_bank=2, banks=(original.banks[0], "offline-upgrade"))
        return configured, upgraded, (original,)

    def prepare_restore(self, snapshot_id, changes, *, deadline):
        return True

    def record(self, device, operation, status):
        return True

    def dry_run(self, change, *, deadline):
        return (change.target,)

    def write(self, change, *, deadline):
        assert change.target == stage.Device(FAKE_IP, "ap")
        assert change.operation == "config write"
        # The shared Tachyon fake rejects config writes. The request proves dispatch.
        response = self.client.post(CONFIG, json={})
        self.write_statuses.append(response.status_code)
        response.raise_for_status()


@pytest.mark.parametrize(("in_inventory", "serial", "selected"), [
    pytest.param(False, DEV_SERIAL, False, id="missing"),
    pytest.param(True, "offline-production-serial", False, id="production"),
    pytest.param(True, "offline-customer-serial", False, id="customer"),
    pytest.param(True, DEV_SERIAL, True, id="attached-dev"),
])
def test_stage_dispatch_requires_inventory_and_dev_identity(
    target, admin_password, monkeypatch, in_inventory, serial, selected,
):
    requests = []
    handler = recording_handler(serial, requests)
    with (
        serve_fake_devices({FAKE_IP: handler}),
        target.start(fake_device_ips=(FAKE_IP,)) as manager,
        manager.client() as client,
        httpx.Client(base_url=f"https://{FAKE_IP}", verify=False, trust_env=False, timeout=2) as radio,
    ):
        complete_setup(client, admin_password)
        login(client, "admin", admin_password)
        settings = client.put("/api/settings", json={
            "schedule_enabled": "false",
            "autoupdate_enabled": "false",
            "config_auto_enforce": "false",
            "temperature_unit": "f",
        })
        assert settings.status_code == 200
        if in_inventory:
            added = client.post("/api/aps", data={
                "ip": FAKE_IP, "username": "admin", "password": "fake-password",
            })
            assert added.status_code == 200

        monkeypatch.setattr(stage, "connect", lambda: nullcontext(LocalManagerSession(client)))
        bench = LoopbackBench(radio)
        start = len(requests)
        refusal = "Write completion is unknown" if selected else "No approved Tachyon AP"
        with pytest.raises(stage.Refused, match=refusal):
            stage.run(bench)

        stage_requests = requests[start:]
        assert (("GET", SYSTEM) in stage_requests) is in_inventory
        writes = [
            (method, path) for method, path in requests
            if method != "GET" and (method, path) != ("POST", "/cgi.lua/login")
        ]
        assert writes == ([("POST", CONFIG)] if selected else [])
        assert bench.write_statuses == ([404] if selected else [])
