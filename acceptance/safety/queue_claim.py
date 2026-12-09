import json
import os
import shlex
import subprocess
from datetime import datetime
from functools import cache

from acceptance.target import REPO


class ConfigQueueUnavailable(RuntimeError):
    pass


@cache
def probe_command():
    command = os.environ.get("ACCEPTANCE_QUEUE_CLAIM_COMMAND")
    if command is not None:
        return shlex.split(command)
    subprocess.run(
        ["cargo", "build", "--locked", "--example", "queue_claim_probe"],
        cwd=REPO / "rust", check=True, timeout=300,
    )
    target = os.environ.get("CARGO_TARGET_DIR", "target")
    return [str(REPO / "rust" / target / "debug" / "examples" / "queue_claim_probe")]


def saved_schedule(client):
    saved = client.put("/api/settings", json={
        "schedule_enabled": "true",
        "timezone": "America/Chicago",
        "schedule_days": "sun",
        "schedule_start_hour": "2",
        "schedule_end_hour": "4",
        "firmware_window_ramp_minutes": "[120]",
    })
    assert saved.status_code == 200
    response = client.get("/api/settings")
    assert response.status_code == 200
    settings = response.json()["settings"]
    weekdays = ("mon", "tue", "wed", "thu", "fri", "sat", "sun")
    return {
        "enabled": settings["schedule_enabled"] == "true",
        "timezone": settings["timezone"],
        "weekdays": [weekdays.index(day) for day in settings["schedule_days"].split(",")],
        "start_hour": int(settings["schedule_start_hour"]),
        "end_hour": int(settings["schedule_end_hour"]),
        "ramp_minutes": json.loads(settings["firmware_window_ramp_minutes"]),
    }


def admit(client, site_id, key):
    response = client.post(
        "/api/config-jobs",
        headers={"Idempotency-Key": key},
        json={"site_id": site_id, "stages": ["ap"]},
    )
    if response.status_code in (404, 405):
        raise ConfigQueueUnavailable("Manager has no configuration job admission API.")
    assert response.status_code == 202
    return response.json()["job_id"]


def create_site(client, name):
    response = client.post("/api/sites", data={"name": name})
    assert response.status_code == 200
    return response.json()["id"]


def claim(target, schedule, site_id, job_id, now, expires_at):
    result = subprocess.run(
        probe_command(), text=True, capture_output=True, check=True, timeout=10,
        input=json.dumps({
            **schedule,
            "database": str(target.db_path),
            "site_id": str(site_id),
            "job_id": job_id,
            "now": now,
            "expires_at": expires_at,
        }),
    )
    output = json.loads(result.stdout)
    assert "error" not in output, output
    return output


def utc_ms(instant):
    return int(datetime.fromisoformat(instant).timestamp()) * 1000


def assert_job_state(client, job_id, state):
    result = client.get(f"/api/config-jobs/{job_id}")
    assert result.status_code == 200
    assert result.json() == {"job_id": job_id, "state": state}


def assert_claim_count(client, count):
    result = client.get("/api/audit", params={"action": "lease.claimed"})
    assert result.status_code == 200
    assert result.json()["total"] == count
    assert all(row["result"] == "accepted" for row in result.json()["items"])
