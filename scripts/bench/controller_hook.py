#!/usr/bin/env python3
"""Run bounded offline memory probes for a verified candidate image."""

import json
import math
import os
import pwd
import re
import secrets
import selectors
import socket
import stat
import subprocess
import sys
import tempfile
import time
from contextlib import ExitStack, contextmanager
from pathlib import Path

from memory_probe_contract import parse_memory_result

DOCKER = "/usr/bin/docker"
IMAGE = "ghcr.io/sixtyops/manager"
PROBE = Path(__file__).with_name("rust-memory-probe")
VERIFIER = Path(__file__).with_name("storage_verifier.py")
STORAGE_FILES = {"bench.db": 16 << 20, "bench.db-wal": 32 << 20, "bench.key": 128}
STORAGE_SECONDS = 10
OUTPUT_LIMIT = 4096
NO_CREATE = 42
PROBE_UID = 1500
PROBE_GID = 1500
RUN_LABEL = "com.sixtyops.bench.run"
MEMORY_LIMIT = str(1024 ** 3)
CGROUP_ROOT = Path("/sys/fs/cgroup")
PROC_ROOT = Path("/proc")
HELPER = Path("/usr/bin/busybox")
READELF = "/usr/bin/readelf"
FIXTURE_ROOT = Path("/var/lib/sixtyops-bench")
SETUP_JOURNAL = FIXTURE_ROOT / "previous.json"
FIXTURE_SOCKET = "/bench-fixture.sock"
SETUP_SECONDS = 5
FREEZE_SECONDS = 2
MEASUREMENT_SECONDS = 30
RSS_SAMPLE_SECONDS = 0.1
READY = b'{"ready":true}'


class MissingCounterError(RuntimeError):
    pass


class FreezeTimeoutError(TimeoutError):
    pass


class SetupCheckError(ValueError):
    pass


class SetupCleanupError(RuntimeError):
    pass


class StorageCheckError(RuntimeError):
    pass


class NoCreateError(RuntimeError):
    pass


def _remaining(deadline):
    seconds = deadline - time.monotonic()
    if seconds <= 0:
        raise TimeoutError("memory probe deadline expired")
    return seconds


def _read_probe(command, deadline):
    _remaining(deadline)
    with subprocess.Popen(
        command, stdin=subprocess.DEVNULL, stdout=subprocess.PIPE, stderr=subprocess.DEVNULL,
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


def _isolation():
    return [
        "--pull", "never", "--log-driver", "none", "--no-healthcheck",
        "--network", "none", "--cgroupns", "private", "--read-only", "--cap-drop", "ALL",
        "--security-opt", "no-new-privileges", "--pids-limit", "128",
        "--memory", MEMORY_LIMIT, "--memory-swap", MEMORY_LIMIT, "--cpus", "1",
        "--tmpfs", f"/tmp:rw,noexec,nosuid,nodev,size=128m,uid={PROBE_UID},gid={PROBE_GID},mode=700",
        "--tmpfs", f"/app/data:rw,noexec,nosuid,nodev,size=128m,uid={PROBE_UID},gid={PROBE_GID},mode=700",
        "--user", f"{PROBE_UID}:{PROBE_GID}",
    ]


def _docker(deadline, *args):
    return subprocess.run(
        [DOCKER, *args], check=True, stdout=subprocess.PIPE, stderr=subprocess.DEVNULL,
        text=True, timeout=_remaining(deadline),
    ).stdout.strip()


def _fields(path):
    return dict(line.split(maxsplit=1) for line in path.read_text().splitlines())


def _identity(container_id, deadline):
    pid = _docker(deadline, "inspect", "-f", "{{.State.Pid}}", container_id)
    if not re.fullmatch(r"[1-9][0-9]*", pid):
        raise ValueError("probe container has no live host PID")
    process = PROC_ROOT / pid
    paths = [line[3:] for line in (process / "cgroup").read_text().splitlines()
             if line.startswith("0::/")]
    if len(paths) != 1:
        raise ValueError("probe PID has no unique cgroup v2 path")
    root = CGROUP_ROOT.resolve()
    cgroup = (root / paths[0].lstrip("/")).resolve(strict=True)
    if not cgroup.is_relative_to(root) or cgroup.name not in (container_id, f"docker-{container_id}.scope"):
        raise ValueError("probe cgroup identity mismatch")
    return process, cgroup, _start_ticks(process)


def _start_ticks(process):
    fields = (process / "stat").read_text().rsplit(")", 1)[1].split()
    if fields[0] in ("Z", "X", "x"):
        raise ValueError("probe process exited")
    return int(fields[19])


def _check_limits(cgroup):
    try:
        memory = (cgroup / "memory.max").read_text().strip()
        swap = (cgroup / "memory.swap.max").read_text().strip()
    except FileNotFoundError as error:
        raise MissingCounterError("host counter is missing") from error
    if memory != MEMORY_LIMIT or swap != "0":
        raise ValueError("probe cgroup memory or swap limit does not match")


def _freeze(cgroup, deadline, on_request=None):
    end = min(deadline, time.monotonic() + FREEZE_SECONDS)
    (cgroup / "cgroup.freeze").write_text("1")
    try:
        if on_request is not None:
            on_request()
    finally:
        while True:
            _remaining(end)
            if _fields(cgroup / "cgroup.events")["frozen"] == "1":
                break
            time.sleep(min(0.02, _remaining(end)))


def _reset_peak(peak):
    if int(peak.read()) <= 0:
        raise ValueError("invalid probe cgroup peak")
    peak.seek(0)
    peak.write("0")
    peak.flush()
    peak.seek(0)
    if int(peak.read()) <= 0:
        raise ValueError("invalid probe cgroup peak after reset")


def _check_oom(cgroup):
    events = _fields(cgroup / "memory.events")
    if any(int(events[key]) != 0 for key in ("oom", "oom_kill")):
        raise ValueError("probe recorded an OOM event")


def _rss(process):
    status = dict(line.split(":", 1) for line in (process / "status").read_text().splitlines())
    readings = []
    for field in ("VmRSS", "VmHWM"):
        value, unit = status[field].split()
        if int(value) <= 0 or unit != "kB":
            raise ValueError("invalid probe RSS counter")
        readings.append(int(value))
    return tuple(readings)


def _reset_rss(process):
    baseline, _ = _rss(process)
    (process / "clear_refs").write_text("5")
    _rss(process)
    return baseline


def _check_counters(process, cgroup):
    with (cgroup / "memory.peak").open("r+") as peak:
        _reset_peak(peak)
    _check_oom(cgroup)
    _reset_rss(process)


def _lookup(deadline, name):
    return _docker(deadline, "container", "ls", "-aq", "--no-trunc", "--filter", f"name=^/{name}$")


def _save_setup_id(name, run_id, container_id):
    state = json.loads(SETUP_JOURNAL.read_text(encoding="utf-8"))
    if (state.get("setup_container") != name or state.get("run_id") != run_id
            or "setup_container_id" in state):
        raise ValueError("setup journal does not match the current create")
    state["setup_container_id"] = container_id
    _write_journal(state)


def _arm_deadline(container_id, deadline):
    state = json.loads(SETUP_JOURNAL.read_text(encoding="utf-8"))
    if state.get("setup_container_id") != container_id or "measurement_deadline" in state:
        raise ValueError("setup journal does not match the current measurement")
    state["measurement_deadline"] = deadline
    _write_journal(state)


def _record_final_freeze(container_id):
    state = json.loads(SETUP_JOURNAL.read_text(encoding="utf-8"))
    if state.get("setup_container_id") != container_id or "measurement_deadline" not in state:
        raise ValueError("setup journal does not match the final freeze")
    state["final_freeze_requested"] = True
    _write_journal(state)


def _write_journal(state):
    temp = SETUP_JOURNAL.with_suffix(".tmp")
    fd = os.open(temp, os.O_WRONLY | os.O_CREAT | os.O_TRUNC | os.O_NOFOLLOW, 0o600)
    with os.fdopen(fd, "w", encoding="utf-8") as handle:
        json.dump(state, handle)
        handle.flush()
        os.fsync(handle.fileno())
    os.replace(temp, SETUP_JOURNAL)
    fd = os.open(SETUP_JOURNAL.parent, os.O_RDONLY | os.O_DIRECTORY)
    try:
        os.fsync(fd)
    finally:
        os.close(fd)


@contextmanager
def _isolated_setup(image, name, mount, entrypoint, args, deadline, run_id, options=()):
    work_end = deadline - 10
    try:
        if _lookup(work_end, name):
            raise ValueError("reserved bench setup container already exists")
    except (OSError, ValueError, subprocess.SubprocessError) as error:
        raise NoCreateError("Docker create did not start") from error
    try:
        container_id = _docker(
            work_end, "create", "--name", name, "--label", f"{RUN_LABEL}={run_id}",
            *_isolation(), "--workdir", "/",
            "--mount", mount, *options, "--entrypoint", entrypoint, image, *args,
        )
    except (FileNotFoundError, PermissionError, TimeoutError) as error:
        raise NoCreateError("Docker create could not start") from error
    if not re.fullmatch(r"[0-9a-f]{64}", container_id):
        raise ValueError("Docker did not return a setup container ID")
    _save_setup_id(name, run_id, container_id)
    cgroup = None
    try:
        setup_end = min(work_end, time.monotonic() + SETUP_SECONDS)
        _docker(setup_end, "start", container_id)
        identity = _identity(container_id, setup_end)
        process, cgroup, start_ticks = identity
        time.sleep(_remaining(setup_end))
        try:
            _freeze(cgroup, work_end)
        except TimeoutError as error:
            raise FreezeTimeoutError("setup freeze timed out") from error
        if _identity(container_id, work_end) != identity:
            raise ValueError("probe identity changed during freeze")
        _check_limits(cgroup)
        yield container_id, process, cgroup, start_ticks
    except (MissingCounterError, FreezeTimeoutError, StorageCheckError):
        raise
    except Exception as error:
        raise SetupCheckError(str(error)) from error
    finally:
        try:
            removed = (_docker(deadline, "rm", "-f", container_id) == container_id
                       and not _lookup(deadline, name) and (cgroup is None or not cgroup.exists()))
        except (OSError, subprocess.SubprocessError, TimeoutError) as error:
            raise SetupCleanupError("Docker setup cleanup failed") from error
        if not removed:
            raise SetupCleanupError("Docker did not confirm setup cleanup")


def _check_static_helper(deadline):
    headers = subprocess.run(
        [READELF, "-lW", str(HELPER)], check=True, capture_output=True, text=True,
        timeout=min(5, _remaining(deadline)),
    ).stdout
    types = {fields[0] for line in headers.splitlines() if (fields := line.split())}
    if "LOAD" not in types or "INTERP" in types:
        raise ValueError("preflight helper must be a static executable")


def _preflight(image, deadline, run_id):
    try:
        _check_static_helper(deadline)
    except (OSError, ValueError, subprocess.SubprocessError) as error:
        raise NoCreateError("preflight helper check failed") from error
    helper_mount = f"type=bind,src={HELPER},dst=/busybox,readonly"
    with _isolated_setup(image, "sixtyops-bench-preflight", helper_mount, "/busybox",
                         ["sleep", "60"], deadline, run_id) as (_, process, cgroup, _):
        try:
            _check_counters(process, cgroup)
        except (FileNotFoundError, KeyError) as error:
            raise MissingCounterError("host counter is missing") from error


def _fixture_records(count):
    def config(index):
        interfaces = {
            f"lan{port}": {
                "ifname": f"eth0.{port}", "proto": "static", "ipaddr": f"198.51.100.{index}",
                "netmask": "255.255.255.0", "gateway": "198.51.100.254",
                "dns": ["203.0.113.53", "203.0.113.54"], "mtu": 1500, "zone": f"lan{port}",
            }
            for port in range(1, 9 + index % 9)
        }
        return {"network": {"interfaces": interfaces}, "system": {"name": secrets.token_hex(16)}}

    return {
        f"192.0.2.{index}": json.dumps(config(index), sort_keys=True, separators=(",", ":"))
        for index in range(1, count + 1)
    }


def _serve_fixture(client, fixtures, served, deadline):
    end = min(deadline, time.monotonic() + 0.02)
    request = bytearray()
    try:
        while len(request) < 16:
            client.settimeout(_remaining(end))
            chunk = client.recv(16 - len(request))
            if not chunk:
                break
            request.extend(chunk)
        address = request.decode("ascii")
        record = fixtures.get(address)
        if address != "ready" and record is None:
            return
        client.settimeout(_remaining(end))
        client.sendall(READY if record is None else record.encode("utf-8"))
        if record is not None:
            served.add(address)
    except (TimeoutError, ConnectionError, UnicodeDecodeError):
        return


def _serve_interval(gate, process, start_ticks, deadline, fixtures, served):
    sampled_max = 0
    next_sample = time.monotonic()
    with selectors.DefaultSelector() as ready:
        ready.register(gate, selectors.EVENT_READ)
        while (now := time.monotonic()) < deadline:
            if now >= next_sample:
                if _start_ticks(process) != start_ticks:
                    raise ValueError("probe process changed during measurement")
                sampled_max = max(sampled_max, _rss(process)[0])
                next_sample = now + RSS_SAMPLE_SECONDS
            wait = max(0, min(next_sample, deadline) - time.monotonic())
            if ready.select(wait) and time.monotonic() < deadline:
                client, _ = gate.accept()
                with client:
                    _serve_fixture(client, fixtures, served, deadline)
    if sampled_max == 0:
        raise ValueError("probe has no RSS sample in the measured interval")
    return sampled_max


def _measure(gate, identity, work_end, fixtures, served):
    cid, process, cgroup, start_ticks = identity
    if _fields(cgroup / "cgroup.events")["frozen"] != "1":
        raise ValueError("probe is not frozen before measurement")
    with (cgroup / "memory.peak").open("r+") as peak:
        _reset_peak(peak)
        baseline = _reset_rss(process)
        _check_oom(cgroup)
        deadline = time.monotonic() + MEASUREMENT_SECONDS
        if deadline + FREEZE_SECONDS + STORAGE_SECONDS >= work_end:
            raise TimeoutError("insufficient time for measured interval")
        _arm_deadline(cid, deadline)
        try:
            _remaining(deadline)
            (cgroup / "cgroup.freeze").write_text("0")
            sampled_max = _serve_interval(gate, process, start_ticks, deadline, fixtures, served)
        finally:
            try:
                gate.close()
            finally:
                try:
                    _freeze(cgroup, work_end, lambda: _record_final_freeze(cid))
                except TimeoutError as error:
                    raise FreezeTimeoutError("final freeze timed out") from error
        if _identity(cid, work_end) != (process, cgroup, start_ticks):
            raise ValueError("probe identity changed during measurement")
        peak.seek(0)
        peak_bytes = int(peak.read())
        if not 0 < peak_bytes <= int(MEMORY_LIMIT):
            raise ValueError("invalid measured cgroup peak")
        _check_oom(cgroup)
        final, high_water = _rss(process)
        return {
            "cgroup_peak_bytes": peak_bytes,
            "host_rss_kib": {"baseline": baseline, "final": final,
                             "sampled_max": sampled_max, "high_water": high_water},
        }


def _copy_storage(file_dir, name, target, limit, deadline):
    _remaining(deadline)
    fd = os.open(name, os.O_RDONLY | os.O_NOFOLLOW | os.O_NONBLOCK, dir_fd=file_dir)
    with os.fdopen(fd, "rb") as source:
        info = os.fstat(source.fileno())
        if not stat.S_ISREG(info.st_mode) or info.st_nlink != 1 or not 0 < info.st_size <= limit:
            raise StorageCheckError("invalid probe storage file")
        with target.open("xb") as destination:
            pending = info.st_size
            while pending:
                _remaining(deadline)
                chunk = source.read(min(pending, 65536))
                if not chunk:
                    raise StorageCheckError("short probe storage read")
                destination.write(chunk)
                pending -= len(chunk)
            if source.read(1):
                raise StorageCheckError("probe storage size changed")


def _verify_storage(identity, fixtures, served, deadline):
    cid, process, cgroup, start_ticks = identity
    if served != fixtures.keys():
        raise StorageCheckError("probe did not fetch all fixture records")
    if (_identity(cid, deadline) != (process, cgroup, start_ticks)
            or _fields(cgroup / "cgroup.events")["frozen"] != "1"):
        raise StorageCheckError("probe identity or freeze changed before extraction")
    account = pwd.getpwnam("nobody")
    if not account.pw_uid or not account.pw_gid:
        raise StorageCheckError("invalid storage verifier user")

    with tempfile.TemporaryDirectory(prefix="probe-storage-", dir="/tmp") as path:
        directory = Path(path)
        root_fd = os.open(process / "root", os.O_RDONLY | os.O_DIRECTORY)
        try:
            file_dir = os.open("tmp", os.O_RDONLY | os.O_DIRECTORY | os.O_NOFOLLOW, dir_fd=root_fd)
            try:
                for name, limit in STORAGE_FILES.items():
                    target = directory / name
                    _copy_storage(file_dir, name, target, limit, deadline)
                    target.chmod(0o400)
                    os.chown(target, account.pw_uid, account.pw_gid)
            finally:
                os.close(file_dir)
        finally:
            os.close(root_fd)

        os.chown(directory, account.pw_uid, account.pw_gid)
        subprocess.run(
            ["/usr/bin/python3", "-I", str(VERIFIER)], cwd=directory, env={},
            user=account.pw_uid, group=account.pw_gid, extra_groups=[],
            input=json.dumps(fixtures).encode("utf-8"),
            stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL,
            check=True, timeout=_remaining(deadline),
        )
    _remaining(deadline)


def _fixture_setup(image, deadline, run_id, count):
    with ExitStack() as stack:
        try:
            directory = stack.enter_context(tempfile.TemporaryDirectory(dir=FIXTURE_ROOT))
            gate = stack.enter_context(socket.socket(socket.AF_UNIX))
            path = Path(directory) / "fixture.sock"
            gate.bind(str(path))
            path.chmod(0o666)
            gate.listen(128)
            gate.setblocking(False)
            source = Path(directory) / "rust-memory-probe"
            source.write_bytes(PROBE.read_bytes())
            source.chmod(0o555)
            fixtures = _fixture_records(count)
        except OSError as error:
            raise NoCreateError("fixture socket setup failed") from error
        mount = f"type=bind,src={path},dst={FIXTURE_SOCKET},readonly"
        options = [
            "--mount", f"type=bind,src={source},dst=/bench-probe,readonly",
            "-e", f"SIXTYOPS_MEMORY_CONFIG_COUNT={count}",
            "-e", f"SIXTYOPS_MEMORY_FIXTURE={FIXTURE_SOCKET}",
            "-e", "MANAGER_DB_PATH=/tmp/bench.db",
        ]
        with _isolated_setup(image, "sixtyops-bench-fixture-setup", mount, "/bench-probe",
                             [], deadline, run_id, options) as identity:
            try:
                evidence = _measure(gate, identity, deadline - 10, fixtures, served := set())
            except (FileNotFoundError, KeyError) as error:
                raise MissingCounterError("host counter is missing") from error
            try:
                _verify_storage(identity, fixtures, served,
                                min(deadline - 10, time.monotonic() + STORAGE_SECONDS))
            except (OSError, ValueError, KeyError, subprocess.SubprocessError) as error:
                raise StorageCheckError("probe storage verification failed") from error
            return {**evidence, "storage_verified": True}


def _run_probe(digest, run_id, name, count, deadline):
    command = [
        DOCKER, "create", "--name", name, "--label", f"{RUN_LABEL}={run_id}",
        *_isolation(),
        "-e", f"SIXTYOPS_MEMORY_CONFIG_COUNT={count}",
        "--mount", f"type=bind,src={PROBE},dst=/bench-probe,readonly",
        "-e", "MANAGER_DB_PATH=/tmp/bench.db", "--entrypoint", "/bench-probe",
        IMAGE + "@" + digest,
    ]
    try:
        _remaining(deadline)
        process = subprocess.Popen(command, stdout=subprocess.PIPE, stderr=subprocess.PIPE, text=True)
    except (OSError, TimeoutError) as error:
        raise NoCreateError("Docker create could not start") from error
    with process:
        try:
            output, error_output = process.communicate(timeout=_remaining(deadline))
        finally:
            if process.poll() is None:
                process.kill()
        if process.returncode != 0:
            if (not output.strip() and any(
                    line.startswith("Error response from daemon:")
                    and "Conflict" not in line
                    and "is already in use" not in line
                    for line in error_output.splitlines())):
                sys.exit(48)
            raise RuntimeError("Docker create failed")
    container_id = output.strip()
    if not re.fullmatch(r"[0-9a-f]{64}", container_id):
        raise ValueError("Docker did not return a memory probe container ID")
    output = _read_probe([DOCKER, "start", "-a", container_id], deadline)
    result = parse_memory_result(output, count)
    _remaining(deadline)
    return result


def main():
    if sys.argv[1:2] == ["recover-freeze"]:
        container_id, raw_deadline = sys.argv[2:]
        deadline = float(raw_deadline)
        if not math.isfinite(deadline) or not re.fullmatch(r"[0-9a-f]{64}", container_id):
            raise ValueError("invalid recovery freeze arguments")
        identity = _identity(container_id, deadline)
        try:
            _freeze(identity[1], deadline)
        except TimeoutError as error:
            raise FreezeTimeoutError("recovery freeze timed out") from error
        if _identity(container_id, deadline) != identity:
            raise ValueError("probe identity changed during recovery")
        return
    if sys.argv[1:2] in (["preflight"], ["fixture-setup"]):
        mode, digest, raw_deadline, run_id, *counts = sys.argv[1:]
        if counts not in ([["100"], ["200"]] if mode == "fixture-setup" else [[]]):
            raise NoCreateError("invalid bench setup size")
        deadline = float(raw_deadline)
        if (not math.isfinite(deadline) or not re.fullmatch(r"sha256:[0-9a-f]{64}", digest)
                or not re.fullmatch(r"[0-9a-f]{32}", run_id)):
            raise NoCreateError("invalid bench setup arguments")
        image = IMAGE + "@" + digest
        if mode == "preflight":
            return _preflight(image, deadline, run_id)
        print(json.dumps(_fixture_setup(image, deadline, run_id, int(counts[0]))))
        return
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
    except MissingCounterError:
        sys.exit(43)
    except FreezeTimeoutError:
        sys.exit(44)
    except SetupCleanupError:
        sys.exit(45)
    except StorageCheckError:
        sys.exit(47)
    except SetupCheckError:
        sys.exit(46)
    except Exception as error:
        print("memory bench failed: " + type(error).__name__, file=sys.stderr)
        sys.exit(1)
