#!/usr/bin/env python3
"""Run bounded offline memory probes for a verified candidate image."""

import json
import os
import re
import subprocess
import sys
from pathlib import Path

from memory_probe_contract import validate_memory_result

DOCKER = "/usr/bin/docker"
TIMEOUT = "/usr/bin/timeout"
IMAGE = "ghcr.io/sixtyops/manager"
PROBE = Path(__file__).with_name("memory_probe.py")
OUTPUT_LIMIT = 4096
PROBE_UID = 1500
PROBE_GID = 1500


def _run_probe(digest, count):
    command = [
        TIMEOUT, "--signal=TERM", "--kill-after=5", "600", DOCKER, "run", "--rm", "-i",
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
    with PROBE.open("rb") as source:
        process = subprocess.Popen(command, stdin=source, stdout=subprocess.PIPE,
                                   stderr=subprocess.DEVNULL)
        try:
            output = process.stdout.read(OUTPUT_LIMIT + 1)
            if len(output) > OUTPUT_LIMIT:
                process.kill()
                raise ValueError("memory probe output exceeds its limit")
            status = process.wait(timeout=610)
        except (OSError, subprocess.TimeoutExpired):
            process.kill()
            process.wait()
            raise
    if status != 0:
        raise RuntimeError("memory probe failed")
    result = json.loads(output)
    return validate_memory_result(result, count)


def main():
    digest = os.environ.get("SIXTYOPS_BENCH_DIGEST", "")
    if not re.fullmatch(r"sha256:[0-9a-f]{64}", digest):
        raise ValueError("invalid candidate digest")
    results = {f"memory_{count}": _run_probe(digest, count) for count in (100, 200)}
    sys.stdout.write(json.dumps(results, separators=(",", ":")) + "\n")


if __name__ == "__main__":
    try:
        main()
    except Exception as error:
        print("memory bench failed: " + type(error).__name__, file=sys.stderr)
        sys.exit(1)
