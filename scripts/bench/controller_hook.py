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
from contextlib import closing
from pathlib import Path

from memory_probe_contract import CGROUP_MEMORY_LIMIT_BYTES, parse_memory_result

DOCKER = "/usr/bin/docker"
IMAGE = "ghcr.io/sixtyops/manager"
PROBE = Path(__file__).with_name("memory_probe.py")
OUTPUT_LIMIT = 4096
NO_CREATE = 42
PROBE_UID = 1500
PROBE_GID = 1500
RUN_LABEL = "com.sixtyops.bench.run"
CGROUP_ROOT = Path("/sys/fs/cgroup")
PROC_ROOT = Path("/proc")


class NoCreateError(RuntimeError):
    pass


def _remaining(deadline):
    seconds = deadline - time.monotonic()
    if seconds <= 0:
        raise TimeoutError("memory probe deadline expired")
    return seconds


class ProbeError(ValueError):
    pass


def _inspect(container_id, field, deadline):
    return subprocess.run(
        [DOCKER, "inspect", "-f", field, container_id],
        check=True, capture_output=True, text=True, timeout=_remaining(deadline),
    ).stdout.strip()


def _resolve_cgroup(container_id, deadline, root):
    pid = _inspect(container_id, "{{.State.Pid}}", deadline)
    if not re.fullmatch(r"[1-9][0-9]*", pid):
        raise ProbeError("invalid probe container PID")
    try:
        paths = [line[3:] for line in (PROC_ROOT / pid / "cgroup").read_text().splitlines()
                 if line.startswith("0::/")]
    except OSError as error:
        raise ProbeError("probe PID cgroup is unavailable") from error
    if len(paths) != 1:
        raise ProbeError("probe cgroup v2 path is unavailable")
    root = root.resolve()
    directory = (root / paths[0].lstrip("/")).resolve()
    if not directory.is_relative_to(root) or container_id not in directory.name:
        raise ProbeError("probe cgroup identity mismatch")
    if not directory.is_dir():
        raise ProbeError("probe cgroup directory is missing")
    return directory


def _read_counter(handle):
    handle.seek(0)
    value = int(handle.read())
    if value <= 0:
        raise ProbeError("invalid cgroup memory counter")
    return value


def _check_memory_limits(cgroup):
    try:
        memory_limit = (cgroup / "memory.max").read_text().strip()
        swap_limit = (cgroup / "memory.swap.max").read_text().strip()
    except OSError as error:
        raise ProbeError("cgroup memory or swap limit is missing") from error
    if memory_limit != str(CGROUP_MEMORY_LIMIT_BYTES) or swap_limit != "0":
        raise ProbeError("cgroup memory or swap limit does not match the probe contract")


def _reset_peak(peak, cgroup):
    try:
        with (cgroup / "memory.current").open() as current:
            _read_counter(current)
        # The kernel resets to current usage and keeps the reset on this file descriptor.
        if peak.write("0") != 1:
            raise ProbeError("cgroup memory.peak reset write was incomplete")
        peak.flush()
        _read_counter(peak)
    except (OSError, ValueError) as error:
        raise ProbeError("could not reset and read cgroup memory.peak or read memory.current") from error


def _measure_interval(peak, cgroup):
    try:
        interval_peak = _read_counter(peak)
        events = dict(line.split() for line in (cgroup / "memory.events").read_text().splitlines())
        oom, oom_kill = int(events["oom"]), int(events["oom_kill"])
    except (OSError, ValueError, KeyError) as error:
        raise ProbeError("missing or invalid cgroup memory.peak or memory.events counters") from error
    if oom or oom_kill:
        raise ProbeError("probe cgroup recorded an OOM event")
    if interval_peak > CGROUP_MEMORY_LIMIT_BYTES:
        raise ProbeError("cgroup interval peak exceeds memory limit")
    return interval_peak


def _probe_lines(stdout, deadline):
    pending = bytearray()
    remaining = OUTPUT_LIMIT
    with selectors.DefaultSelector() as ready:
        ready.register(stdout, selectors.EVENT_READ)
        while ready.select(_remaining(deadline)):
            chunk = os.read(stdout.fileno(), remaining + 1)
            if not chunk:
                if pending:
                    raise ProbeError("probe output ended with an incomplete line")
                return
            remaining -= len(chunk)
            if remaining < 0:
                raise ProbeError("memory probe output exceeds its limit")
            pending.extend(chunk)
            while (end := pending.find(b"\n")) >= 0:
                yield bytes(pending[:end])
                del pending[:end + 1]
    raise TimeoutError("memory probe output deadline expired")


def _read_probe(command, deadline, container_id, root):
    _remaining(deadline)
    with subprocess.Popen(command, stdin=subprocess.PIPE, stdout=subprocess.PIPE,
                          stderr=subprocess.DEVNULL, bufsize=0) as process:
        try:
            output = bytearray()
            interval_peak = None
            with closing(_probe_lines(process.stdout, deadline)) as lines:
                first = next(lines, None)
                if first != b"interval-start":
                    raise ProbeError("probe interval-start marker is missing")
                cgroup = _resolve_cgroup(container_id, deadline, root)
                _check_memory_limits(cgroup)
                try:
                    peak = (cgroup / "memory.peak").open("r+")
                except OSError as error:
                    raise ProbeError("cannot open cgroup memory.peak for reset") from error
                with peak:
                    _reset_peak(peak, cgroup)
                    process.stdin.write(b"continue\n")
                    for line in lines:
                        if line == b"interval-end":
                            interval_peak = _measure_interval(peak, cgroup)
                            _remaining(deadline)
                            process.stdin.write(b"continue\n")
                            process.stdin.close()
                            break
                        if line == b"interval-start":
                            raise ProbeError("duplicate probe interval-start marker")
                        output.extend(line + b"\n")
                    if interval_peak is None:
                        raise ProbeError("probe interval-end marker is missing")
                    if next(lines, None) is not None:
                        raise ProbeError("probe output after interval-end")
            if process.wait(timeout=_remaining(deadline)) != 0:
                raise ProbeError("memory probe exited with an error")
            if _inspect(container_id, "{{.State.OOMKilled}}", deadline) != "false":
                raise ProbeError("probe exit OOM status is missing or indicates an OOM kill")
            return output, interval_peak
        finally:
            if process.poll() is None:
                process.kill()


def _run_probe(digest, run_id, name, count, deadline, *, cgroup_root=None):
    if cgroup_root is None:
        cgroup_root = CGROUP_ROOT
    try:
        source = PROBE.read_text(encoding="utf-8")
    except OSError as error:
        raise NoCreateError("trusted memory probe source is unavailable") from error
    command = [
        DOCKER, "create", "-i", "--name", name, "--label", f"{RUN_LABEL}={run_id}",
        "--pull", "never", "--log-driver", "none", "--no-healthcheck",
        "--network", "none", "--read-only", "--cap-drop", "ALL",
        "--security-opt", "no-new-privileges", "--pids-limit", "128",
        "--memory", str(CGROUP_MEMORY_LIMIT_BYTES),
        "--memory-swap", str(CGROUP_MEMORY_LIMIT_BYTES), "--cpus", "1",
        "--tmpfs", f"/tmp:rw,noexec,nosuid,nodev,size=128m,uid={PROBE_UID},gid={PROBE_GID},mode=700",
        "--tmpfs", f"/app/data:rw,noexec,nosuid,nodev,size=128m,uid={PROBE_UID},gid={PROBE_GID},mode=700",
        "--user", f"{PROBE_UID}:{PROBE_GID}",
        "-e", f"SIXTYOPS_MEMORY_CONFIG_COUNT={count}",
        "-e", "SIXTYOPS_DB_PATH=/tmp/bench.db", "--entrypoint", "python",
        IMAGE + "@" + digest, "-c", source,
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
    output, cgroup_peak = _read_probe(
        [DOCKER, "start", "-ai", container_id], deadline, container_id, cgroup_root,
    )
    result = parse_memory_result(output, count)
    result["cgroup_peak_bytes"] = cgroup_peak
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
    except (TimeoutError, subprocess.TimeoutExpired):
        print("memory bench failed: memory probe deadline expired", file=sys.stderr)
        sys.exit(1)
    except ProbeError as error:
        print(f"memory bench failed: {error}", file=sys.stderr)
        sys.exit(1)
    except Exception as error:
        print("memory bench failed: " + type(error).__name__, file=sys.stderr)
        sys.exit(1)
