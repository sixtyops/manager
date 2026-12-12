"""Public API contract for the Rust scheduled config compliance worker."""

from dataclasses import replace
from datetime import UTC, datetime
import json
import os
from pathlib import Path
import shlex
import sqlite3
import subprocess

import pytest

from acceptance.auth import complete_setup, login
from acceptance.fakes.tachyon import FakeTachyonConfig, _capture
from acceptance.fakes.server import serve_fake_devices
from acceptance.safety.arming import arm_job
from acceptance.safety.queue_claim import ConfigQueueUnavailable, create_site
from acceptance.target import REPO
from acceptance.test_inventory import verify_inventory_recovery


@pytest.mark.timeout(120)
@pytest.mark.known_bug(
    reason="Python v1 does not implement the v2 Rust config compliance worker/executor.",
    issue="https://github.com/sixtyops/manager/issues/1298",
)
def test_config_compliance_public_run_path(target, admin_password):
    if target.name != "rust":
        raise ConfigQueueUnavailable("Python v1 has no configuration compliance worker.")
    before = _capture("management_zone_dhcp") | {
        "system": {"users": [{"username": "fake-admin", "password_hash": "synthetic-marker"}]},
        "services": {
            "ntp": {"enabled": True, "servers": ["time.old.example"]},
            "remote_syslog": {"enabled": False, "port": 5514, "proto": "tcp", "mode": "local"},
            "snmp": {"enabled": False, "v2": {"ro": {"enabled": False, "community": "old"}}},
        },
        "unknown": {"unchanged": 7},
    }
    desired = json.loads(json.dumps(before))
    desired["services"]["ntp"]["servers"][0] = "time.new.example"
    desired["services"]["remote_syslog"].update(server="192.0.2.44", enabled=True)
    desired["services"]["snmp"].update(enabled=True)
    desired["services"]["snmp"]["v2"]["ro"].update(enabled=True, community="synthetic-community")
    events = []
    fake = FakeTachyonConfig(before, "1.15.1-rev-8541", events)
    handler = fake.handler()
    system = json.loads(handler.replies[("/cgi.lua/status", "system")])
    system["system"]["model"] = "TNA-303L-65"
    handler.replies[("/cgi.lua/status", "system")] = json.dumps(system).encode()
    command = shlex.split(os.environ.get("ACCEPTANCE_TACHYON_NTP_COMMAND", ""))
    if not command:
        subprocess.run(
            ["cargo", "build", "--locked", "--example", "tachyon_ntp_probe"],
            cwd=REPO / "rust", check=True, timeout=300,
        )
        cargo_target = Path(os.environ.get("CARGO_TARGET_DIR", "target"))
        command = [str(REPO / "rust" / cargo_target / "debug" / "examples" / "tachyon_ntp_probe")]

    with serve_fake_devices({"127.0.0.1": handler}) as fingerprint:
        pin = list(bytes.fromhex(fingerprint))
        with target.start() as manager, manager.client() as client:
            complete_setup(client, admin_password)
            login(client, "admin", admin_password)
            verify_inventory_recovery(client)
            site = create_site(client, "Config compliance")
            credentials = {"username": "loopback-admin", "password": "synthetic-community"}
            registered = client.post("/api/devices", json=credentials | {
                "site_id": site, "ip": "127.0.0.1", "role": "ap",
                "vendor": "tachyon", "model": "TNA-303L-65",
            })
            assert registered.status_code == 200, registered.text
            device = registered.json()["id"]
            hour = datetime.now(UTC).hour
            start_hour, end_hour = (hour - 1) % 24, (hour + 2) % 24
            assert client.put("/api/settings", json={
                "schedule_enabled": "true", "timezone": "UTC",
                "schedule_days": "mon,tue,wed,thu,fri,sat,sun",
                "schedule_start_hour": str(start_hour), "schedule_end_hour": str(end_hour),
                "firmware_window_ramp_minutes": "[120]",
            }).status_code == 200
            session = client.cookies["session_id"]
            origin = manager.url
        with sqlite3.connect(target.db_path) as db:
            community_secret, community_version = db.execute(
                "SELECT secret_id, secret_version FROM devices WHERE id=?", (device,),
            ).fetchone()
        draft = {
            "scope": {"level": "ap", "id": str(device)},
            "apply_method": "read-modify-write",
            "standard": {
                "ntp": "time.new.example",
                "syslog": "192.0.2.44",
                "snmp": {"secret": {"id": community_secret, "version": community_version}},
            },
        }

        observation = subprocess.run(
            command,
            input=json.dumps({
                "database": str(target.db_path), "target_id": device, "site_id": site,
                "fake": "127.0.0.1:443", "pin": pin, "origin": origin,
                "start_hour": start_hour, "end_hour": end_hour, "model": "TNA-303L-65",
                **credentials, "cookie": f"session_id={session}",
            }),
            text=True, capture_output=True, timeout=15,
        )
        assert observation.returncode == 0, observation.stderr
        serial = json.loads(observation.stdout)["serial"]
        assert serial

        with target.start() as manager, manager.client() as client:
            login(client, "admin", admin_password)
            unproved = client.post("/api/config-jobs/preview", json=draft)
            assert unproved.status_code == 200, unproved.text
            assert unproved.json()["change_class"] == "Unknown"

        probe = replace(target, start_command=command + ["--serve"])
        with probe.start() as manager, manager.client() as client:
            login(client, "admin", admin_password)
            preview = client.post("/api/config-jobs/preview", json=draft)
            assert preview.status_code == 200, preview.text
            assert preview.json()["change_class"] == "Safe", [
                gap.get("reasons") for gap in preview.json().get("capability_gaps", [])
            ]
            accepted = client.post(
                "/api/config-jobs/approve",
                headers={"Idempotency-Key": "config-compliance-public-run"},
                json={"draft": draft, "proof": preview.json()["proof"]},
            )
            assert accepted.status_code == 202, accepted.text
            job_id = accepted.json()["job_id"]

            unarmed = client.post(f"/api/config-jobs/{job_id}/run")
            assert unarmed.status_code == 409
            assert not [event for event in events if event[0] in {"dry_run", "write"}]
            arm_job(client, target.db_path, job_id, datetime.now(UTC).date().isoformat())
            run = client.post(f"/api/config-jobs/{job_id}/run")
            assert run.status_code == 200, run.text
            assert run.json() == {"job_id": job_id, "state": "done"}
            assert [event[0] for event in events].count("dry_run") == 1
            assert [event[0] for event in events].count("write") == 1
            assert fake.config == desired
            with sqlite3.connect(target.db_path) as db:
                job_state = db.execute("SELECT state FROM queue_jobs WHERE id=?", (job_id,)).fetchone()
                attempt = db.execute(
                    "SELECT outcome, pre_push_id, post_push_id FROM config_write_attempts WHERE job_id=?",
                    (job_id,),
                ).fetchone()
                snapshot = db.execute(
                    "SELECT ciphertext FROM config_snapshots WHERE id=?", (attempt[1],),
                ).fetchone()
            assert job_state == ("done",)
            assert attempt[0] == "succeeded" and attempt[1] is not None and attempt[2] is not None
            assert snapshot is not None and snapshot[0] != json.dumps(before)

            second = client.post("/api/config-jobs/preview", json=draft | {
                "standard": draft["standard"] | {"ntp": "time.later.example"},
            })
            assert second.status_code == 200
            second_job = client.post(
                "/api/config-jobs/approve",
                headers={"Idempotency-Key": "config-compliance-global-stop"},
                json={"draft": draft | {"standard": draft["standard"] | {"ntp": "time.later.example"}},
                      "proof": second.json()["proof"]},
            )
            assert second_job.status_code == 202, second_job.text
            second_job_id = second_job.json()["job_id"]
            arm_job(client, target.db_path, second_job_id, datetime.now(UTC).date().isoformat())
            stop = client.post("/api/config/stop", json={"reason": "acceptance safety check"})
            assert stop.status_code == 200
            blocked = client.post(f"/api/config-jobs/{second_job_id}/run")
            assert blocked.status_code == 409
            assert [event[0] for event in events].count("write") == 1

