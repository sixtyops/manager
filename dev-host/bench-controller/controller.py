#!/usr/bin/env python3
"""Root-owned controller for one isolated sixtyops manager bench cycle."""

import argparse
import fcntl
import json
import os
import re
import stat
import subprocess
import sys
import time
from pathlib import Path

ROOT = Path("/var/lib/sixtyops-bench")
SPOOL = Path("/var/spool/sixtyops-bench")
LOCK = Path("/run/lock/sixtyops-bench.lock")
STATE = ROOT / "previous.json"
CONTAINER = "sixtyops-dev"
ROLLBACK_CONTAINER = "sixtyops-dev-rollback"
IMAGE = "ghcr.io/sixtyops/manager"
DEADLINE = 1800
DEV_TAG = re.compile(r"^v[0-9]+\.[0-9]+\.[0-9]+-dev[0-9]+$")
DOCKER = "/usr/bin/docker"
GH = "/usr/bin/gh"


def docker(*args, timeout=60):
    return subprocess.run([DOCKER, *args], check=True, text=True,
                          capture_output=True, timeout=timeout).stdout.strip()


def validate_request(data):
    if not isinstance(data, dict) or set(data) != {"digest", "sha", "tag"}:
        raise ValueError("request must contain only digest, sha, and tag")
    digest, sha, tag = data["digest"], data["sha"], data["tag"]
    if not isinstance(digest, str) or not re.fullmatch(r"sha256:[0-9a-f]{64}", digest):
        raise ValueError("digest must be sha256 followed by 64 lowercase hex digits")
    if not isinstance(sha, str) or not re.fullmatch(r"[0-9a-f]{40}", sha):
        raise ValueError("sha must contain 40 lowercase hex digits")
    if not isinstance(tag, str) or not DEV_TAG.fullmatch(tag):
        raise ValueError("tag must match vX.Y.Z-devN")
    return {"digest": digest, "sha": sha, "tag": tag}


def record_state():
    inspect = json.loads(docker("inspect", CONTAINER))[0]
    state = {"image": inspect["Config"]["Image"], "config": inspect["Config"],
             "host_config": inspect["HostConfig"], "name": CONTAINER}
    ROOT.mkdir(mode=0o700, parents=True, exist_ok=True)
    temp = STATE.with_suffix(".tmp")
    with temp.open("w", encoding="utf-8") as handle:
        os.chmod(temp, 0o600)
        json.dump(state, handle)
        handle.flush()
        os.fsync(handle.fileno())
    os.replace(temp, STATE)
    fd = os.open(ROOT, os.O_RDONLY)
    try:
        os.fsync(fd)
    finally:
        os.close(fd)
    return state


def restore():
    if not STATE.exists():
        return
    rollback = subprocess.run([DOCKER, "inspect", ROLLBACK_CONTAINER],
                              capture_output=True, text=True, timeout=30)
    if rollback.returncode == 0:
        subprocess.run([DOCKER, "rm", "-f", CONTAINER], check=False,
                       capture_output=True, timeout=120)
        docker("rename", ROLLBACK_CONTAINER, CONTAINER)
    current = subprocess.run([DOCKER, "inspect", CONTAINER],
                              capture_output=True, text=True, timeout=30)
    if current.returncode != 0:
        raise RuntimeError("saved container is missing; restore cannot continue")
    docker("start", CONTAINER, timeout=120)
    wait_health()
    STATE.unlink()
    fd = os.open(ROOT, os.O_RDONLY)
    try:
        os.fsync(fd)
    finally:
        os.close(fd)


def wait_health():
    end = time.monotonic() + 120
    while time.monotonic() < end:
        try:
            result = subprocess.run([DOCKER, "exec", CONTAINER,
                                     "python", "-c", "import urllib.request; urllib.request.urlopen('http://127.0.0.1:8000/healthz', timeout=3)"],
                                    capture_output=True, timeout=8)
            if result.returncode == 0:
                return
        except (subprocess.TimeoutExpired, OSError):
            pass
        time.sleep(2)
    raise RuntimeError("container health check failed")


def run_candidate(request):
    image = f"{IMAGE}@{request['digest']}"
    docker("pull", image, timeout=300)
    subprocess.run([GH, "attestation", "verify", image,
                    "--repo", "sixtyops/manager"], check=True, timeout=120)
    current = json.loads(docker("inspect", CONTAINER))[0]
    state = {"image": current["Config"]["Image"], "config": current["Config"],
             "host_config": current["HostConfig"], "name": CONTAINER}
    if state["image"] != IMAGE and not state["image"].startswith(IMAGE + "@"):
        raise RuntimeError("current container image is outside the fixed Manager image")
    record_state()
    docker("stop", CONTAINER, timeout=120)
    docker("rename", CONTAINER, ROLLBACK_CONTAINER)
    volumes = []
    try:
        args = ["run", "-d", "--name", CONTAINER, "--network", "none",
                "--read-only", "--cap-drop", "ALL", "--security-opt", "no-new-privileges",
                "--pids-limit", "256", "--memory", "2g", "--cpus", "2"]
        for path in ("/app/data", "/app/firmware", "/app/backups"):
            vol = "bench-" + os.urandom(12).hex()
            docker("volume", "create", vol)
            volumes.append(vol)
            args += ["--mount", f"type=volume,src={vol},dst={path}"]
        args += ["-e", "ADMIN_USERNAME=bench", "-e", "ADMIN_PASSWORD=bench-only", image]
        docker(*args, timeout=120)
        wait_health()
        # Slice 3 installs the fixed trusted test and memory-probe hook here.
        subprocess.run(["/usr/bin/timeout", "--signal=TERM", str(DEADLINE),
                        "/usr/local/libexec/sixtyops-bench-hook"], check=True, timeout=DEADLINE + 30)
    finally:
        try:
            restore()
        finally:
            for volume in volumes:
                docker("volume", "rm", "-f", volume)


def process_request(path):
    fd = os.open(path, os.O_RDONLY | getattr(os, "O_NOFOLLOW", 0))
    try:
        if not stat.S_ISREG(os.fstat(fd).st_mode):
            raise ValueError("request must be a regular file")
        with os.fdopen(fd, encoding="utf-8") as request_file:
            raw = json.load(request_file)
            fd = -1
    finally:
        if fd >= 0:
            os.close(fd)
    request = validate_request(raw)
    path.unlink()
    run_candidate(request)


def main():
    parser = argparse.ArgumentParser()
    parser.add_argument("--recover", action="store_true")
    parser.add_argument("request", nargs="?")
    args = parser.parse_args()
    LOCK.parent.mkdir(parents=True, exist_ok=True)
    with LOCK.open("w") as lock:
        fcntl.flock(lock, fcntl.LOCK_EX | fcntl.LOCK_NB)
        if args.recover:
            restore()
            return 0
        if STATE.exists():
            raise RuntimeError("previous restore is incomplete; recovery must pass first")
        if not args.request:
            raise ValueError("request file is required")
        request_path = Path(args.request)
        if request_path.parent != SPOOL or request_path.is_symlink():
            raise ValueError("request must be a regular file in the fixed spool")
        process_request(request_path)
    return 0


if __name__ == "__main__":
    try:
        sys.exit(main())
    except Exception as exc:
        print(f"bench controller failed: {exc}", file=sys.stderr)
        sys.exit(1)
