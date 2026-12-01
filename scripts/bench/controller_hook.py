#!/usr/bin/env python3
"""Run the fixed trusted bench tools and emit one bounded JSON result."""

import json
import os
import re
import subprocess
import sys
from pathlib import Path

TRUSTED = Path("/usr/local/libexec/sixtyops-bench/trusted")
ACCESS = Path("/etc/sixtyops-bench")
DOCKER = "/usr/bin/docker"
IMAGE = "ghcr.io/sixtyops/manager"
PYTHON = TRUSTED.parent / "venv/bin/python"


def run_json(command, *, env=None, timeout=1800):
    result = subprocess.run(command, check=True, text=True, capture_output=True,
                            timeout=timeout, env=env)
    data = json.loads(result.stdout)
    if not isinstance(data, dict):
        raise ValueError("trusted bench tool returned invalid output")
    return data


def main():
    digest = os.environ.get("SIXTYOPS_BENCH_DIGEST", "")
    tag = os.environ.get("SIXTYOPS_BENCH_TAG", "")
    sha = os.environ.get("SIXTYOPS_BENCH_SHA", "")
    candidate = os.environ.get("SIXTYOPS_BENCH_CANDIDATE", "")
    if not re.fullmatch(r"sha256:[0-9a-f]{64}", digest):
        raise ValueError("invalid controller digest")
    if not re.fullmatch(r"v[0-9]+\.[0-9]+\.[0-9]+-dev[0-9]+", tag):
        raise ValueError("invalid controller tag")
    if not re.fullmatch(r"[0-9a-f]{40}", sha) or candidate != "sixtyops-dev":
        raise ValueError("invalid controller request")

    inspected = subprocess.run([DOCKER, "inspect", candidate], check=True,
                               text=True, capture_output=True, timeout=10)
    containers = json.loads(inspected.stdout)
    if len(containers) != 1 or containers[0]["Config"]["Image"] != IMAGE + "@" + digest:
        raise ValueError("candidate image does not match the request")

    # These tools and tests are installed from the reviewed controller package.
    integration = run_json([
        str(PYTHON), str(TRUSTED / "integration_runner.py"),
        "--candidate", candidate,
        "--digest", digest,
        "--tag", tag,
        "--manager-access", str(ACCESS / "manager-readonly"),
        "--device-access", str(ACCESS / "devices-readonly"),
        "--ca", str(ACCESS / "dev-ca.pem"),
    ])
    if (set(integration) != {"passed", "failed", "skipped"}
            or any(type(value) is not int or value < 0 or value > 10000
                   for value in integration.values())):
        raise ValueError("trusted integration runner returned invalid counts")

    memory = {}
    for size in (100, 200):
        output = subprocess.run([
            DOCKER, "run", "--rm", "-i", "--network", "none", "--read-only",
            "--cap-drop", "ALL", "--security-opt", "no-new-privileges",
            "--pids-limit", "128", "--memory", "1g", "--cpus", "1",
            "--tmpfs", "/tmp:rw,noexec,nosuid,size=128m",
            "--tmpfs", "/app/data:rw,noexec,nosuid,size=128m",
            "-e", "SIXTYOPS_MEMORY_CONFIG_COUNT=" + str(size),
            "-e", "SIXTYOPS_DB_PATH=/tmp/bench.db", IMAGE + "@" + digest,
            "python", "-"], input=(TRUSTED / "memory_probe.py").read_text(),
            check=True, text=True, capture_output=True, timeout=600)
        result = json.loads(output.stdout)
        if (not isinstance(result, dict)
                or set(result) != {"retained_rss_mb", "peak_rss_mb"}):
            raise ValueError("memory probe returned invalid output")
        memory[str(size)] = result

    version = subprocess.run([DOCKER, "exec", candidate, "python", "-c",
                              "from updater import __version__; print(__version__)"] ,
                             check=True, text=True, capture_output=True, timeout=10).stdout.strip()
    if not re.fullmatch(r"[A-Za-z0-9.+_-]{1,64}", version):
        raise ValueError("candidate version is invalid")
    if version != tag[1:]:
        raise ValueError("candidate version does not match the requested tag")
    result = {
        "digest": digest,
        "version": version,
        "health": "healthy",
        "integration": integration,
        "memory_100": memory["100"],
        "memory_200": memory["200"],
    }
    sys.stdout.write(json.dumps(result, separators=(",", ":")) + "\n")


if __name__ == "__main__":
    try:
        main()
    except Exception as error:
        # Do not include subprocess output, credentials, or exception details.
        print("trusted bench failed: " + type(error).__name__, file=sys.stderr)
        sys.exit(1)
