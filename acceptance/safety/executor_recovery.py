"""Start the fault example with inputs from the public Manager API."""

import json
import os
import secrets
import shlex
import subprocess
from contextlib import contextmanager
from functools import cache

from acceptance.auth import complete_setup, login
from acceptance.safety.arming import arm_job
from acceptance.safety.queue_claim import ConfigQueueUnavailable, create_site, saved_schedule, utc_ms
from acceptance.target import REPO
from acceptance.test_inventory import verify_inventory_recovery

START = utc_ms("2026-12-13T08:00:00+00:00")
LEASE = 10_000


@cache
def probe_command():
    command = os.environ.get("ACCEPTANCE_EXECUTOR_RECOVERY_COMMAND")
    if command is not None:
        return shlex.split(command)
    subprocess.run(
        ["cargo", "build", "--locked", "--example", "executor_recovery_probe"],
        cwd=REPO / "rust", check=True, timeout=300,
    )
    target = os.environ.get("CARGO_TARGET_DIR", "target")
    return [str(REPO / "rust" / target / "debug" / "examples" / "executor_recovery_probe")]


def prepare_job(target, password):
    with target.start() as manager, manager.client() as client:
        complete_setup(client, password)
        login(client, "admin", password)
        if client.get("/api/config/stop").status_code == 404:
            raise ConfigQueueUnavailable("Manager has no persistent configuration executor.")
        verify_inventory_recovery(client)
        site = create_site(client, "Fake configuration")
        device = client.post("/api/devices", json={
            "site_id": site, "role": "ap", "vendor": "fake", "model": "fake-ap",
            "ip": "192.0.2.30", "username": "acceptance-user",
            "password": secrets.token_urlsafe(24),
        })
        assert device.status_code == 200
        target_id = device.json()["id"]
        saved_schedule(client)
        job = client.post("/api/config-jobs", json={
            "device_id": target_id, "changes": {"ntp": "192.0.2.13"},
        })
        assert job.status_code == 202
        job_id = job.json()["job_id"]
        arm_job(client, manager.db_path, job_id, "2026-12-13")
        return {"site_id": str(site), "job_id": job_id, "target_id": target_id}


@contextmanager
def restarted_client(target, password):
    with target.start() as manager, manager.client() as client:
        login(client, "admin", password)
        yield client


def step(target, job, fake, offset=0, *, fault="none"):
    result = subprocess.run(
        probe_command(), text=True, capture_output=True, timeout=15,
        input=json.dumps({
            **job, "database": str(target.db_path), "fake": fake,
            "utc_ms": START + offset, "fault": fault,
        }),
    )
    if fault == "crash_after_dispatch":
        assert result.returncode == 75, result.stdout
        return None
    result.check_returncode()
    output = json.loads(result.stdout)
    assert "error" not in output, output
    return output


def job_path(job):
    return f"/api/config-jobs/{job['job_id']}"


def job_status(client, job):
    response = client.get(job_path(job))
    assert response.status_code == 200
    return response.json()
