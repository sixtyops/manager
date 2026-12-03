#!/usr/bin/env python3
"""Run bounded offline memory probes for a verified candidate image."""

import json
import math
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
NO_CREATE = 42
PROBE_UID = 1500
PROBE_GID = 1500
RUN_LABEL = "com.sixtyops.bench.run"


class NoCreateError(RuntimeError):
    pass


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


def _run_probe(digest, run_id, name, count, deadline):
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
    try:
        _remaining(deadline)
        process = subprocess.Popen(command, stdout=subprocess.PIPE, stderr=subprocess.DEVNULL, text=True)
    except (OSError, TimeoutError) as error:
        raise NoCreateError("Docker create could not start") from error
    with process:
        try:
            output, _ = process.communicate(timeout=_remaining(deadline))
        finally:
            if process.poll() is None:
                process.kill()
        if process.returncode != 0:
            raise RuntimeError("Docker create failed")
    container_id = output.strip()
    if not re.fullmatch(r"[0-9a-f]{64}", container_id):
        raise ValueError("Docker did not return a memory probe container ID")
    output = _read_probe([DOCKER, "start", "-ai", container_id], deadline)
    result = parse_memory_result(output, count)
    _remaining(deadline)
    return result


def main():
    try:
        digest, run_id, name, raw_count, raw_deadline = sys.argv[1:]
        deadline = float(raw_deadline)
        if not math.isfinite(deadline) or not re.fullmatch(r"sha256:[0-9a-f]{64}", digest):
            raise ValueError
        if (not re.fullmatch(r"[0-9a-f]{32}", run_id)
                or raw_count not in ("100", "200")
                or name != f"bench-{run_id}-memory-{raw_count}"):
            raise ValueError
    except ValueError as error:
        raise NoCreateError("invalid memory probe arguments") from error
    count = int(raw_count)
    results = {f"memory_{count}": _run_probe(digest, run_id, name, count, deadline)}
    sys.stdout.write(json.dumps(results, separators=(",", ":")) + "\n")


if __name__ == "__main__":
    try:
        main()
    except NoCreateError as error:
        print(str(error), file=sys.stderr)
        sys.exit(NO_CREATE)
    except Exception as error:
        print("memory bench failed: " + type(error).__name__, file=sys.stderr)
        sys.exit(1)
