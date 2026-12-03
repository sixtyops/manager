#!/usr/bin/env python3
"""Run bounded offline memory probes for a verified candidate image."""

import json
import os
import re
import selectors
import subprocess
import sys
import time
from pathlib import Path

from memory_probe_contract import parse_memory_result

DOCKER = "/usr/bin/docker"
IMAGE = "ghcr.io/sixtyops/manager"
PROBE = Path(__file__).with_name("memory_probe.py")
OUTPUT_LIMIT = 4096
PROBE_LIMIT = 600
CLEANUP_RESERVE = 15
PROBE_UID = 1500
PROBE_GID = 1500
RUN_LABEL = "com.sixtyops.bench.run"


def _remaining(deadline):
    seconds = deadline - time.monotonic()
    if seconds <= 0:
        raise TimeoutError("memory probe deadline expired")
    return seconds


def _read_probe(command, deadline):
    _remaining(deadline)
    with PROBE.open("rb") as source, subprocess.Popen(
        command, stdin=source, stdout=subprocess.PIPE, stderr=subprocess.DEVNULL,
    ) as process:
        try:
            output = bytearray()
            with selectors.DefaultSelector() as ready:
                ready.register(process.stdout, selectors.EVENT_READ)
                while True:
                    if not ready.select(_remaining(deadline)):
                        raise TimeoutError("memory probe output deadline expired")
                    chunk = os.read(process.stdout.fileno(), OUTPUT_LIMIT + 1 - len(output))
                    if not chunk:
                        break
                    output.extend(chunk)
                    if len(output) > OUTPUT_LIMIT:
                        raise ValueError("memory probe output exceeds its limit")
            if process.wait(timeout=_remaining(deadline)) != 0:
                raise RuntimeError("memory probe failed")
            return output
        finally:
            if process.poll() is None:
                process.kill()


def _run_probe(digest, run_id, name, count):
    deadline = time.monotonic() + PROBE_LIMIT
    work_deadline = deadline - CLEANUP_RESERVE
    command = [
        DOCKER, "create", "-i", "--name", name, "--label", f"{RUN_LABEL}={run_id}",
        "--pull", "never", "--log-driver", "none", "--no-healthcheck",
        "--network", "none", "--read-only", "--cap-drop", "ALL",
        "--security-opt", "no-new-privileges", "--pids-limit", "128",
        "--memory", "1g", "--cpus", "1",
        "--tmpfs", f"/tmp:rw,noexec,nosuid,nodev,size=128m,uid={PROBE_UID},gid={PROBE_GID},mode=700",
        "--tmpfs", f"/app/data:rw,noexec,nosuid,nodev,size=128m,uid={PROBE_UID},gid={PROBE_GID},mode=700",
        "--user", f"{PROBE_UID}:{PROBE_GID}",
        "-e", f"SIXTYOPS_MEMORY_CONFIG_COUNT={count}",
        "-e", "SIXTYOPS_DB_PATH=/tmp/bench.db", "--entrypoint", "python",
        IMAGE + "@" + digest, "-",
    ]
    created = subprocess.run(
        command, check=True, stdout=subprocess.PIPE, stderr=subprocess.DEVNULL,
        timeout=_remaining(work_deadline), text=True,
    )
    container_id = created.stdout.strip()
    if not re.fullmatch(r"[0-9a-f]{64}", container_id):
        raise ValueError("Docker did not return a memory probe container ID")
    try:
        output = _read_probe([DOCKER, "start", "-ai", container_id], work_deadline)
        result = parse_memory_result(output, count)
        _remaining(work_deadline)
    finally:
        removed = subprocess.run(
            [DOCKER, "rm", "-f", container_id], check=True, stdout=subprocess.PIPE,
            stderr=subprocess.DEVNULL, timeout=_remaining(deadline), text=True,
        )
        if removed.stdout.strip() != container_id:
            raise RuntimeError("Docker did not confirm memory probe removal")
    return result


def main():
    digest, run_id, *names = sys.argv[1:]
    if not re.fullmatch(r"sha256:[0-9a-f]{64}", digest):
        raise ValueError("invalid candidate digest")
    counts = (100, 200)
    if (not re.fullmatch(r"[0-9a-f]{32}", run_id)
            or names != [f"bench-{run_id}-memory-{count}" for count in counts]):
        raise ValueError("invalid memory probe identity")
    results = {
        f"memory_{count}": _run_probe(digest, run_id, name, count)
        for count, name in zip(counts, names)
    }
    sys.stdout.write(json.dumps(results, separators=(",", ":")) + "\n")


if __name__ == "__main__":
    try:
        main()
    except Exception as error:
        print("memory bench failed: " + type(error).__name__, file=sys.stderr)
        sys.exit(1)
