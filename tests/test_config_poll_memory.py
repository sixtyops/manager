import asyncio
import gc
import hashlib
import io
import json
import os
import runpy
import shutil
import socket
import sqlite3
import subprocess
import sys
import tempfile
import time
import tracemalloc
from contextlib import closing, contextmanager
from pathlib import Path
from types import SimpleNamespace

import pytest
from cryptography.fernet import Fernet, InvalidToken

from updater import crypto, database as db, logging_filter
from updater.poller import NetworkPoller
from updater.vendors import init_vendors
from updater.vendors.tachyon import TachyonDriver
from updater.vendors.tachyon.client import TachyonClient
from scripts.bench.memory_probe_contract import validate_memory_result


@pytest.mark.parametrize("count", [100, 200])
def test_memory_probe_result_contract(count):
    result = {
        "configs": count,
        "successful_fetches": count,
        "stored_snapshots": count,
        "retained_rss_mb": 12.5,
        "peak_rss_mb": 15.0,
        "allocation_growth_mb": 8.0,
    }
    assert validate_memory_result(result, count) is result


@pytest.mark.parametrize("changes", [
    {"successful_fetches": 99},
    {"stored_snapshots": 99},
    {"peak_rss_mb": 10.0},
    {"allocation_growth_mb": float("inf")},
    {"extra": 1},
])
def test_memory_probe_result_contract_rejects_incomplete_or_invalid_results(changes):
    result = {
        "configs": 100,
        "successful_fetches": 100,
        "stored_snapshots": 100,
        "retained_rss_mb": 12.5,
        "peak_rss_mb": 15.0,
        "allocation_growth_mb": 8.0,
    }
    result.update(changes)
    with pytest.raises(ValueError):
        validate_memory_result(result, 100)


def _rss_bytes():
    for line in Path("/proc/self/status").read_text().splitlines():
        if line.startswith("VmRSS:"):
            return int(line.split()[1]) * 1024
    raise RuntimeError("VmRSS is missing from /proc/self/status")


@pytest.mark.asyncio
@pytest.mark.skipif(
    not sys.platform.startswith("linux") or not Path("/proc/self/status").exists(),
    reason="RSS gate requires Linux and /proc/self/status",
)
async def test_daily_config_poll_rss_growth_stays_below_limit(monkeypatch, mock_db, capsys):
    fixture_dir = Path(__file__).parent / "fixtures" / "tachyon"
    config = json.loads((fixture_dir / "management_zone_static.json").read_text())
    interfaces = json.loads((fixture_dir / "ap_interfaces.json").read_text())["interfaces"]
    config["network"]["interfaces"] = {
        name: {"enabled": True, "mtu": 1500, "macaddr": "02:00:00:00:00:02"}
        for name in interfaces
    }

    def device_config(ip):
        return json.dumps(
            {**config, "system": {"name": ip, "location": "Offline lab"}},
            sort_keys=True,
            separators=(",", ":"),
        )

    async def connect(self):
        return True

    fetched_ips = []

    async def curl(self, method, path):
        assert (method, path) == ("GET", "/cgi.lua/config")
        await asyncio.sleep(0)
        fetched_ips.append(self.ip)
        return 200, device_config(self.ip)

    init_vendors()
    monkeypatch.setattr(TachyonDriver, "connect", connect)
    monkeypatch.setattr(TachyonClient, "_curl", curl)
    monkeypatch.setattr(logging_filter, "_secrets", set())
    monkeypatch.setattr(logging_filter, "_device_tokens", {})
    monkeypatch.setattr(logging_filter, "_pattern", None)
    ips = [f"192.0.2.{i}" for i in range(1, 201)]
    for ip in ips:
        db.upsert_access_point(ip, "offline", "offline-fixture")
    db.get_setting("config_poll_enabled")
    poller = NetworkPoller()

    gc.collect()
    before = _rss_bytes()
    await poller.poll_all_configs()
    first_poll_ips, fetched_ips = fetched_ips, []
    await poller.poll_all_configs()
    gc.collect()
    growth = _rss_bytes() - before
    growth_mib = growth / (1024 ** 2)
    rss_result = f"RSS grew by {growth_mib:.3f} MiB (limit 256 MiB)"
    with capsys.disabled():
        print(rss_result)
    expected_ips = sorted(ips)
    assert sorted(first_poll_ips) == expected_ips
    assert sorted(fetched_ips) == expected_ips
    rows = mock_db.execute("SELECT ip FROM device_configs WHERE deleted_at IS NULL").fetchall()
    assert sorted(row["ip"] for row in rows) == expected_ips
    assert growth <= 256 * 1024 ** 2, rss_result


@pytest.mark.asyncio
async def test_daily_config_poll_releases_fleet_configs(monkeypatch, mock_db):
    fixture_dir = Path(__file__).parent / "fixtures" / "tachyon"
    config = json.loads((fixture_dir / "management_zone_static.json").read_text())
    interfaces = json.loads((fixture_dir / "ap_interfaces.json").read_text())["interfaces"]
    config["network"]["interfaces"] = {
        name: {"enabled": True, "mtu": 1500, "macaddr": "02:00:00:00:00:02"}
        for name in interfaces
    }

    def device_config(ip):
        return json.dumps(
            {**config, "system": {"name": ip, "location": "Offline lab"}},
            sort_keys=True,
            separators=(",", ":"),
        )

    async def connect(self):
        return True

    async def curl(self, method, path):
        assert (method, path) == ("GET", "/cgi.lua/config")
        await asyncio.sleep(0)
        return 200, device_config(self.ip)

    init_vendors()
    monkeypatch.setattr(TachyonDriver, "connect", connect)
    monkeypatch.setattr(TachyonClient, "_curl", curl)
    monkeypatch.setattr(logging_filter, "_secrets", set())
    monkeypatch.setattr(logging_filter, "_device_tokens", {})
    monkeypatch.setattr(logging_filter, "_pattern", None)
    ips = [f"192.0.2.{i}" for i in range(1, 101)]
    for ip in ips:
        db.upsert_access_point(ip, "offline", "offline-fixture")
    registered_secrets = len(logging_filter._secrets)
    db.get_setting("config_poll_enabled")
    poller = NetworkPoller()

    gc.collect()
    tracemalloc.start()
    try:
        before, _ = tracemalloc.get_traced_memory()
        await poller.poll_all_configs()
        gc.collect()
        after, poll_peak = tracemalloc.get_traced_memory()
        tracemalloc.reset_peak()
        await poller._poll_missing_configs()
        _, priming_peak = tracemalloc.get_traced_memory()
    finally:
        tracemalloc.stop()

    fleet_bytes = sum(len(device_config(ip)) for ip in ips)
    mib = 1024 ** 2
    print(
        f"Fleet JSON {fleet_bytes / mib:.3f} MiB, "
        f"poll retained {(after - before) / mib:.3f} MiB, "
        f"poll peak {(poll_peak - before) / mib:.3f} MiB, "
        f"next priming peak above post-poll baseline {(priming_peak - after) / mib:.3f} MiB"
    )
    assert after - before < fleet_bytes / 2
    assert priming_peak - after < fleet_bytes / 2
    rows = mock_db.execute("SELECT ip, config_json, config_hash FROM device_configs").fetchall()
    assert len(rows) == len(ips)
    for row in rows:
        expected = device_config(row["ip"])
        assert crypto.is_encrypted(row["config_json"])
        assert db.get_latest_device_config(row["ip"])["config_json"] == expected
        assert row["config_hash"] == hashlib.sha256(expected.encode()).hexdigest()
    assert len(logging_filter._secrets) == registered_secrets

    mock_db.execute("UPDATE device_configs SET deleted_at = CURRENT_TIMESTAMP WHERE ip = ?", (ips[0],))
    await poller._poll_missing_configs()
    live_rows = mock_db.execute("SELECT COUNT(*) FROM device_configs WHERE deleted_at IS NULL")
    assert live_rows.fetchone()[0] == len(ips)
    assert len(db.get_device_config_history(ips[0])) == 1


def test_probe_excludes_startup_high_water_and_reports_interval_growth(monkeypatch, mock_db, capsys, tmp_path):
    monkeypatch.setenv("SIXTYOPS_MEMORY_CONFIG_COUNT", "100")
    monkeypatch.setattr(db, "init_db", lambda: None)
    monkeypatch.setattr(TachyonDriver, "connect", TachyonDriver.connect)
    monkeypatch.setattr(TachyonClient, "_curl", TachyonClient._curl)
    mebibyte = 1024 ** 2
    allocations = iter([(2 * mebibyte, 2 * mebibyte), (3 * mebibyte, 5 * mebibyte)])
    monkeypatch.setattr(tracemalloc, "get_traced_memory", lambda: next(allocations))
    reset = tmp_path / "clear_refs"
    readings = iter([(64, 64), (70, 82)])

    def open_counter(path, *args, **kwargs):
        if path == "/proc/self/clear_refs":
            return reset.open(*args, **kwargs)
        assert path == "/proc/self/status"
        rss, peak = next(readings)
        if not reset.exists() or reset.read_text() != "5\n":
            peak = 1024
        return io.StringIO(f"VmRSS: {rss * 1024} kB\nVmHWM: {peak * 1024} kB\n")

    probe = Path(__file__).parents[1] / "scripts/bench/memory_probe.py"
    runpy.run_path(str(probe), init_globals={"open": open_counter})
    result = validate_memory_result(json.loads(capsys.readouterr().out), 100)
    assert (result["retained_rss_mb"], result["peak_rss_mb"], result["allocation_growth_mb"]) == (6, 18, 3)


@pytest.fixture
def fake_probe_docker(monkeypatch, tmp_path):
    from scripts.bench import memory_probe_contract

    monkeypatch.setitem(sys.modules, "memory_probe_contract", memory_probe_contract)
    from scripts.bench import controller_hook

    docker = tmp_path / "docker"
    calls = tmp_path / "calls"
    docker.write_text(f"#!{sys.executable}\n" + """
import json
import os
import sys
import tempfile
import time
from pathlib import Path
from types import SimpleNamespace

args = sys.argv[1:]
with Path(__file__).with_name("calls").open("a") as log:
    log.write(json.dumps(args) + "\\n")

mode = os.environ["FAKE_PROBE_MODE"]
cid = "a" * 64
if args[0] == "create":
    assert "--pull" in args and args[args.index("--pull") + 1] == "never"
    assert args[args.index("--network") + 1] == "none"
    assert args[args.index("--log-driver") + 1] == "none"
    if mode != "no_id":
        print(cid)
elif args == ["start", "-ai", cid]:
    if mode == "stall":
        print("{", flush=True)
        time.sleep(30)
    elif mode == "overflow":
        print("x" * 4097)
    elif mode != "empty":
        count = int(os.environ["FAKE_PROBE_COUNT"])
        if mode == "reserved_status":
            sys.exit(42)
        print(json.dumps({
            "configs": count, "successful_fetches": count, "stored_snapshots": count,
            "retained_rss_mb": 0, "peak_rss_mb": 1, "allocation_growth_mb": 1,
        })[:-1] + (', "configs": 100}' if mode == "duplicate" else "}"))
else:
    raise AssertionError(args)
""")
    docker.chmod(0o700)
    monkeypatch.setattr(controller_hook, "DOCKER", str(docker))
    return controller_hook, calls


@pytest.mark.parametrize("count", [100, 200])
def test_hook_runs_both_offline_modes(fake_probe_docker, monkeypatch, capsys, count):
    hook, calls = fake_probe_docker
    monkeypatch.setenv("FAKE_PROBE_MODE", "success")
    monkeypatch.setenv("FAKE_PROBE_COUNT", str(count))
    run_id = "b" * 32
    digest = "sha256:" + "c" * 64
    monkeypatch.setattr(sys, "argv", ["hook", digest, run_id, f"bench-{run_id}-memory-{count}", str(count), str(time.monotonic() + 10)])
    hook.main()
    assert json.loads(capsys.readouterr().out)[f"memory_{count}"]["configs"] == count
    create, start = map(json.loads, calls.read_text().splitlines())
    assert create[-2:] == [hook.IMAGE + "@" + digest, "-"]
    assert f"SIXTYOPS_MEMORY_CONFIG_COUNT={count}" in create
    assert create[create.index("--memory") + 1] == hook.MEMORY_LIMIT
    assert create[create.index("--memory-swap") + 1] == hook.MEMORY_LIMIT
    assert start == ["start", "-ai", "a" * 64]


@pytest.mark.parametrize(("mode", "error"), [
    ("stall", TimeoutError),
    ("reserved_status", RuntimeError),
    ("overflow", ValueError),
    ("duplicate", ValueError),
    ("empty", ValueError),
    ("no_id", ValueError),
])
def test_hook_fails_closed(fake_probe_docker, monkeypatch, mode, error):
    hook, calls = fake_probe_docker
    monkeypatch.setenv("FAKE_PROBE_MODE", mode)
    monkeypatch.setenv("FAKE_PROBE_COUNT", "100")
    run_id = "b" * 32
    with pytest.raises(error):
        hook._run_probe("sha256:" + "c" * 64, run_id, f"bench-{run_id}-memory-100", 100, time.monotonic() + 2)
    operations = [json.loads(line)[0] for line in calls.read_text().splitlines()]
    assert operations == (["create"] if mode == "no_id" else ["create", "start"])


@pytest.mark.parametrize("failure", ["validation", "launch"])
def test_hook_reports_definite_no_create(fake_probe_docker, monkeypatch, tmp_path, failure):
    hook, calls = fake_probe_docker
    run_id = "b" * 32
    digest = "invalid" if failure == "validation" else "sha256:" + "c" * 64
    monkeypatch.setattr(hook, "DOCKER", str(tmp_path / "missing-docker"))
    monkeypatch.setattr(sys, "argv", [
        "hook", digest, run_id, f"bench-{run_id}-memory-100", "100", str(time.monotonic() + 10),
    ])
    if failure == "validation":
        with pytest.raises(SystemExit) as exit_status:
            runpy.run_path(hook.__file__, run_name="__main__")
        assert exit_status.value.code == 42
    else:
        with pytest.raises(hook.NoCreateError):
            hook.main()
    assert not calls.exists()



@pytest.fixture
def fake_setup(fake_probe_docker, monkeypatch, tmp_path, request):
    hook, _ = fake_probe_docker
    cid = "a" * 64
    root = tmp_path / "cg"
    cgroup = root / f"docker-{cid}.scope"
    cgroup.mkdir(parents=True)
    proc = tmp_path / "proc"
    process = proc / "123"
    process.mkdir(parents=True)
    (process / "cgroup").write_text(f"0::/{cgroup.name}\n")
    (process / "stat").write_text("123 (probe) S " + "0 " * 18 + "9001 0")
    (process / "status").write_text("Name:\tprobe\nVmRSS:\t15 kB\nVmHWM:\t20 kB\nx86_Thread_features:\n")
    (cgroup / "memory.max").write_text(hook.MEMORY_LIMIT)
    (cgroup / "memory.swap.max").write_text("0")
    (cgroup / "memory.peak").write_text("150")
    (cgroup / "memory.events").write_text("oom 0\noom_kill 0\n")
    (cgroup / "cgroup.events").write_text("populated 1\nfrozen 1\n")
    monkeypatch.setattr(hook, "CGROUP_ROOT", root)
    monkeypatch.setattr(hook, "PROC_ROOT", proc)
    monkeypatch.setattr(hook, "SETUP_SECONDS", 0.02)
    monkeypatch.setattr(hook, "MEASUREMENT_SECONDS", 0.02)
    monkeypatch.setattr(hook, "HELPER", tmp_path / "trusted-helper")
    readelf = tmp_path / "readelf"
    readelf.write_text("#!/bin/sh\nprintf '  LOAD 0x000000\\n'\n")
    readelf.chmod(0o700)
    monkeypatch.setattr(hook, "READELF", str(readelf))
    journal = tmp_path / "previous.json"
    monkeypatch.setattr(hook, "SETUP_JOURNAL", journal)
    calls = []
    clients = []

    def docker(deadline, command, *args):
        calls.append((command, args))
        if command == "create":
            journal.write_text(json.dumps({
                "setup_container": args[args.index("--name") + 1],
                "run_id": args[args.index("--label") + 1].split("=")[1],
                "candidate_image_id": "sha256:" + "b" * 64,
            }))
            mount = args[args.index("--mount") + 1]
            if hook.FIXTURE_SOCKET in mount:
                client = socket.socket(socket.AF_UNIX)
                clients.append(client)
                client.connect(mount.split("src=", 1)[1].split(",", 1)[0])
                client.sendall(b"ready")
                client.shutdown(socket.SHUT_WR)
            return cid
        if command == "start":
            assert json.loads(journal.read_text())["setup_container_id"] == cid
            return "interval-start\ninterval-end"
        if command == "inspect":
            return "123"
        if command == "rm":
            assert json.loads(journal.read_text())["setup_container_id"] == cid
            shutil.rmtree(cgroup)
            return cid
        assert command == "container"
        return ""

    monkeypatch.setattr(hook, "_docker", docker)
    if not getattr(request, "param", False):
        monkeypatch.setattr(hook, "_verify_storage", lambda *args: None)
    with tempfile.TemporaryDirectory(dir="/tmp") as socket_root:
        monkeypatch.setattr(hook, "FIXTURE_ROOT", Path(socket_root))
        yield hook, process, cgroup, calls, clients
    for client in clients:
        client.close()


def test_candidate_stdout_cannot_release_fixture_gate(fake_setup, monkeypatch):
    hook, _, cgroup, calls, clients = fake_setup
    freeze = hook._freeze

    # This test checks the fixture gate, not RSS sampling. Keep its fake
    # 20 ms setup windows independent of host scheduling.
    monkeypatch.setattr(hook.time, "monotonic", lambda: 100.0)
    monkeypatch.setattr(hook.time, "sleep", lambda _: None)

    def serve_ready(gate, process, start_ticks, deadline, fixtures, served):
        client, _ = gate.accept()
        with client:
            assert client.recv(16) == b"ready"
            client.sendall(hook.READY)
        return 15

    monkeypatch.setattr(hook, "_serve_interval", serve_ready)

    def check_gate(path, deadline, on_request=None):
        if not (path / "cgroup.freeze").exists():
            assert [command for command, _ in calls][-2:] == ["start", "inspect"]
            clients[0].setblocking(False)
            with pytest.raises(BlockingIOError):
                clients[0].recv(1)
        freeze(path, deadline, on_request)
        assert (path / "cgroup.freeze").read_text() == "1"

    monkeypatch.setattr(hook, "_freeze", check_gate)
    assert hook._fixture_setup("image", time.monotonic() + 30, "b" * 32, 100) == {
        "storage_verified": True,
        "cgroup_peak_bytes": 50,
        "host_rss_kib": {"baseline": 15, "final": 15, "sampled_max": 15, "high_water": 20},
    }
    assert clients[0].recv(4096) == hook.READY
    assert [command for command, _ in calls][-2:] == ["rm", "container"]


@pytest.mark.parametrize(("counter", "value"), [("memory.max", "max"), ("memory.swap.max", "1")])
def test_setup_requires_kernel_limit_readback(fake_setup, counter, value):
    hook, _, cgroup, calls, _ = fake_setup
    (cgroup / counter).write_text(value)
    with pytest.raises(ValueError, match="memory or swap limit"):
        hook._preflight("image", time.monotonic() + 20, "b" * 32)
    assert [command for command, _ in calls][-2:] == ["rm", "container"]


@pytest.mark.parametrize("counter", ["memory.max", "memory.swap.max"])
def test_setup_reports_missing_limit_as_host_counter(fake_setup, counter):
    hook, _, cgroup, calls, _ = fake_setup
    (cgroup / counter).unlink()

    with pytest.raises(hook.MissingCounterError, match="host counter is missing"):
        hook._preflight("image", time.monotonic() + 20, "b" * 32)

    assert [command for command, _ in calls][-2:] == ["rm", "container"]


def test_preflight_reports_confirmed_failure_before_create(fake_setup, monkeypatch):
    hook, _, _, calls, _ = fake_setup
    monkeypatch.setattr(hook, "READELF", "/nonexistent/bench-readelf")

    with pytest.raises(hook.NoCreateError, match="preflight helper check failed"):
        hook._preflight("image", time.monotonic() + 20, "b" * 32)

    assert calls == []


def test_setup_id_write_failure_leaves_container_for_recovery(fake_setup, monkeypatch):
    hook, _, _, calls, _ = fake_setup

    def fail_replace(*args):
        raise OSError("journal replace failed")

    monkeypatch.setattr(hook.os, "replace", fail_replace)
    with pytest.raises(OSError, match="journal replace failed"):
        hook._preflight("image", time.monotonic() + 20, "b" * 32)

    assert [command for command, _ in calls] == ["container", "create"]
    assert "setup_container_id" not in json.loads(hook.SETUP_JOURNAL.read_text())


def test_setup_retains_id_when_lookup_fails_after_removal(fake_setup, monkeypatch):
    hook, _, cgroup, calls, _ = fake_setup
    lookup = hook._lookup

    def fail_after_removal(deadline, name):
        if not cgroup.exists():
            raise TimeoutError("setup lookup timed out")
        return lookup(deadline, name)

    monkeypatch.setattr(hook, "_lookup", fail_after_removal)
    with pytest.raises(hook.SetupCleanupError, match="Docker setup cleanup failed"):
        hook._fixture_setup("image", time.monotonic() + 20, "b" * 32, 100)

    assert calls[-1] == ("rm", ("-f", "a" * 64))
    assert json.loads(hook.SETUP_JOURNAL.read_text())["setup_container_id"] == "a" * 64


def test_preflight_resets_host_counters_with_trusted_helper(fake_setup, monkeypatch):
    hook, process, cgroup, calls, _ = fake_setup
    peak_path = cgroup / "memory.peak"
    open_file = Path.open

    class FakePeak(io.StringIO):
        def write(self, value):
            assert value == "0"
            return super().write("050")

        def close(self):
            assert self.getvalue() == "050"
            super().close()

    peak = FakePeak("100")
    monkeypatch.setattr(Path, "open", lambda path, *a, **kw:
                        peak if path == peak_path and a == ("r+",) else open_file(path, *a, **kw))
    hook._preflight("image", time.monotonic() + 20, "b" * 32)
    create = next(args for command, args in calls if command == "create")
    assert create[create.index("--label") + 1] == hook.RUN_LABEL + "=" + "b" * 32
    assert create[create.index("--entrypoint") + 1] == "/busybox"
    assert str(hook.HELPER) in create[create.index("--mount") + 1]
    assert (process / "clear_refs").read_text() == "5"
    assert peak.closed



def test_setup_requires_freeze_acknowledgement(fake_setup, monkeypatch):
    hook, _, cgroup, calls, _ = fake_setup
    (cgroup / "cgroup.events").write_text("populated 1\nfrozen 0\n")
    monkeypatch.setattr(hook, "FREEZE_SECONDS", 0.01)
    with pytest.raises(hook.FreezeTimeoutError):
        hook._preflight("image", time.monotonic() + 20, "b" * 32)
    assert [command for command, _ in calls][-2:] == ["rm", "container"]


@pytest.fixture
def measured_probe(fake_setup, monkeypatch):
    hook, process, cgroup, calls, clients = fake_setup
    events = []
    clock = SimpleNamespace(now=10.0)

    def sleep(seconds):
        clock.now += seconds

    monkeypatch.setattr(hook, "time", SimpleNamespace(monotonic=lambda: clock.now, sleep=sleep))
    monkeypatch.setattr(hook, "SETUP_SECONDS", 5)
    monkeypatch.setattr(hook, "MEASUREMENT_SECONDS", 3)

    class FixtureSelector:
        def __enter__(self):
            return self

        def __exit__(self, *exc):
            pass

        def register(self, gate, event):
            self.gate = gate

        def select(self, timeout):
            if not events or events[-1] == "thaw":
                events.append("serve")
                return True
            sleep(timeout)
            return False

    monkeypatch.setattr(hook.selectors, "DefaultSelector", FixtureSelector)
    write_text = Path.write_text

    def write(path, data, *args, **kwargs):
        if path == cgroup / "cgroup.freeze":
            if data == "0":
                state = json.loads(hook.SETUP_JOURNAL.read_text())
                assert state["measurement_deadline"] == 18
                assert (process / "clear_refs").read_text() == "5"
                events.append("thaw")
            else:
                events.append("freeze")
        return write_text(path, data, *args, **kwargs)

    monkeypatch.setattr(Path, "write_text", write)

    def run():
        return hook._fixture_setup("image", 60, "b" * 32, 100)

    return SimpleNamespace(hook=hook, process=process, cgroup=cgroup, calls=calls,
                           clients=clients, events=events, clock=clock, run=run)


def test_measured_probe_resets_peak_and_includes_freeze_latency(measured_probe, monkeypatch):
    probe = measured_probe
    hook = probe.hook
    open_file = Path.open
    freeze = hook._freeze
    sleep = hook.time.sleep
    counters = probe.cgroup / "cgroup.events"
    freeze_requested_at = []

    class FakePeak(io.StringIO):
        def write(self, value):
            assert value == "0"
            assert probe.events == ["freeze"]
            super().write("150")
            self.truncate()
            return len(value)

        def read(self, *args):
            if probe.events[-1] == "confirmed":
                return "350"
            return super().read(*args)

    peak = FakePeak("900")

    def open_peak(path, *args, **kwargs):
        if path == probe.cgroup / "memory.peak":
            assert args == ("r+",)
            assert not peak.closed
            return peak
        return open_file(path, *args, **kwargs)

    def request_freeze(path, deadline, on_request=None):
        if on_request is not None:
            freeze_requested_at.append(probe.clock.now)
            assert probe.clients[0].recv(4096) == hook.READY
            assert probe.clients[0].recv(1) == b""
            counters.write_text("populated 1\nfrozen 0\n")
        freeze(path, deadline, on_request)

    def acknowledge(seconds):
        sleep(seconds)
        if freeze_requested_at:
            assert json.loads(hook.SETUP_JOURNAL.read_text())["final_freeze_requested"]
            counters.write_text("populated 1\nfrozen 1\n")
            probe.events.append("confirmed")

    docker = hook._docker

    def require_frozen_remove(deadline, command, *args):
        if command == "rm":
            assert probe.events[-1] == "confirmed"
            assert (probe.cgroup / "cgroup.freeze").read_text() == "1"
            assert peak.closed
            probe.events.append("remove")
        return docker(deadline, command, *args)

    monkeypatch.setattr(Path, "open", open_peak)
    monkeypatch.setattr(hook, "_freeze", request_freeze)
    monkeypatch.setattr(hook.time, "sleep", acknowledge)
    monkeypatch.setattr(hook, "_docker", require_frozen_remove)
    assert probe.run()["cgroup_peak_bytes"] == 350
    assert freeze_requested_at == [18]
    assert probe.clock.now > 18
    assert probe.events == ["freeze", "thaw", "serve", "freeze", "confirmed", "remove"]


@pytest.mark.parametrize("counter", ["oom", "oom_kill"])
def test_measured_probe_rejects_oom_after_candidate_completion_marker(measured_probe, monkeypatch, counter):
    probe = measured_probe
    freeze = probe.hook._freeze

    def late_oom(path, deadline, on_request=None):
        if on_request is not None:
            assert probe.clock.now == 18
            events = {"oom": 0, "oom_kill": 0, counter: 1}
            (path / "memory.events").write_text("".join(f"{key} {value}\n" for key, value in events.items()))
        freeze(path, deadline, on_request)

    monkeypatch.setattr(probe.hook, "_freeze", late_oom)
    with pytest.raises(probe.hook.SetupCheckError, match="probe recorded an OOM event"):
        probe.run()
    assert probe.events == ["freeze", "thaw", "serve", "freeze"]
    assert [command for command, _ in probe.calls][-2:] == ["rm", "container"]


@pytest.mark.parametrize("counter", ["memory.peak", "memory.events", "status"])
def test_measured_probe_never_thaws_with_missing_baseline_evidence(measured_probe, counter):
    probe = measured_probe
    root = probe.process if counter == "status" else probe.cgroup
    (root / counter).unlink()
    with pytest.raises(probe.hook.MissingCounterError):
        probe.run()
    assert probe.events == ["freeze"]
    assert "measurement_deadline" not in json.loads(probe.hook.SETUP_JOURNAL.read_text())


def test_measured_probe_never_thaws_if_deadline_cannot_be_saved(measured_probe, monkeypatch):
    probe = measured_probe
    write_journal = probe.hook._write_journal

    def fail_arm(state):
        if "measurement_deadline" in state:
            raise OSError("cannot save deadline")
        write_journal(state)

    monkeypatch.setattr(probe.hook, "_write_journal", fail_arm)
    with pytest.raises(probe.hook.SetupCheckError, match="cannot save deadline"):
        probe.run()
    assert probe.events == ["freeze"]


def test_measured_probe_freezes_before_removal_on_early_exit(measured_probe, monkeypatch):
    probe = measured_probe
    serve = probe.hook._serve_interval

    def exit_early(gate, process, start_ticks, deadline, fixtures, served):
        stat = process / "stat"
        stat.write_text(stat.read_text().replace(") S ", ") Z "))
        return serve(gate, process, start_ticks, deadline, fixtures, served)

    monkeypatch.setattr(probe.hook, "_serve_interval", exit_early)
    with pytest.raises(probe.hook.SetupCheckError, match="probe process exited"):
        probe.run()
    assert probe.events == ["freeze", "thaw", "freeze"]
    assert [command for command, _ in probe.calls][-2:] == ["rm", "container"]


def test_measured_probe_forces_removal_when_final_freeze_times_out(measured_probe, monkeypatch):
    probe = measured_probe
    freeze = probe.hook._freeze

    def stall_freeze(path, deadline, on_request=None):
        if on_request is not None:
            (path / "cgroup.events").write_text("populated 1\nfrozen 0\n")
        freeze(path, deadline, on_request)

    monkeypatch.setattr(probe.hook, "_freeze", stall_freeze)
    with pytest.raises(probe.hook.FreezeTimeoutError, match="final freeze timed out"):
        probe.run()
    assert probe.clock.now == 20
    assert [command for command, _ in probe.calls][-2:] == ["rm", "container"]
    assert json.loads(probe.hook.SETUP_JOURNAL.read_text())["final_freeze_requested"]


def test_measured_probe_requires_final_counters(measured_probe, monkeypatch):
    probe = measured_probe
    freeze = probe.hook._freeze

    def lose_counter(path, deadline, on_request=None):
        freeze(path, deadline, on_request)
        if on_request is not None:
            (path / "memory.events").unlink()

    monkeypatch.setattr(probe.hook, "_freeze", lose_counter)
    with pytest.raises(probe.hook.MissingCounterError):
        probe.run()
    assert probe.events == ["freeze", "thaw", "serve", "freeze"]
    assert [command for command, _ in probe.calls][-2:] == ["rm", "container"]


def test_measured_probe_checks_identity_before_counter_reset(measured_probe, monkeypatch):
    probe = measured_probe
    identity = probe.hook._identity

    def replace_process(container, deadline):
        process, cgroup, ticks = identity(container, deadline)
        return process, cgroup, ticks + (probe.clock.now >= 15)

    monkeypatch.setattr(probe.hook, "_identity", replace_process)
    with pytest.raises(probe.hook.SetupCheckError, match="identity changed during freeze"):
        probe.run()
    assert probe.events == ["freeze"]
    assert not (probe.process / "clear_refs").exists()


def test_measured_probe_rejects_peak_above_ceiling(measured_probe, monkeypatch):
    probe = measured_probe
    freeze = probe.hook._freeze

    def over_limit(path, deadline, on_request=None):
        freeze(path, deadline, on_request)
        if on_request is not None:
            (path / "memory.peak").write_text(str(int(probe.hook.MEMORY_LIMIT) + 1))

    monkeypatch.setattr(probe.hook, "_freeze", over_limit)
    with pytest.raises(probe.hook.SetupCheckError, match="invalid measured cgroup peak"):
        probe.run()
    assert [command for command, _ in probe.calls][-2:] == ["rm", "container"]


@pytest.mark.parametrize("count", [100, 200])
def test_measured_workload_uses_host_fixtures_and_stays_alive(fake_probe_docker, monkeypatch, tmp_path, count):
    from scripts.bench import storage_verifier

    hook, _ = fake_probe_docker
    fixtures = hook._fixture_records(count)
    monkeypatch.setenv("SIXTYOPS_MEMORY_CONFIG_COUNT", str(count))
    monkeypatch.setenv("SIXTYOPS_MEMORY_FIXTURE", "/fixture.sock")
    monkeypatch.setattr(db, "DB_PATH", tmp_path / "bench.db")
    monkeypatch.setattr(crypto, "_KEY_PATH", tmp_path / "bench.key")
    monkeypatch.setattr(crypto, "_fernet", None)
    monkeypatch.setattr(TachyonDriver, "connect", TachyonDriver.connect)
    monkeypatch.setattr(TachyonClient, "_curl", TachyonClient._curl)
    connections = []
    frozen = tmp_path / "frozen"
    frozen.mkdir()

    async def wait_closed():
        pass

    async def connect(path):
        assert path == "/fixture.sock"
        request = []

        def write(address):
            request.append(address.decode("ascii"))
            connections.append(address)

        async def read_fixture():
            address, = request
            return hook.READY if address == "ready" else fixtures[address].encode("utf-8")

        return (SimpleNamespace(read=read_fixture),
                SimpleNamespace(write=write, write_eof=lambda: None, drain=wait_closed,
                                close=lambda: None, wait_closed=wait_closed))

    class Parked(Exception):
        pass

    def stop_parked_probe(seconds):
        assert seconds == 60
        for name in hook.STORAGE_FILES:
            shutil.copyfile(tmp_path / name, frozen / name)
        raise Parked

    def reject_self_counter_access(*args, **kwargs):
        pytest.fail("measured workload accessed its own memory counters")

    monkeypatch.setattr(asyncio, "open_unix_connection", connect)
    monkeypatch.setattr(time, "sleep", stop_parked_probe)
    probe = Path(__file__).parents[1] / "scripts/bench/memory_probe.py"
    with pytest.raises(Parked):
        runpy.run_path(str(probe), init_globals={"open": reject_self_counter_access})

    addresses = [f"192.0.2.{index}" for index in range(1, count + 1)]
    assert connections[0] == b"ready"
    assert sorted(connections[1:]) == sorted(ip.encode("ascii") for ip in addresses)
    storage_verifier.verify(frozen, fixtures)


def test_final_freeze_acknowledged_before_cleanup_if_journal_write_fails(measured_probe, monkeypatch):
    probe = measured_probe
    write_journal = probe.hook._write_journal
    sleep = probe.hook.time.sleep
    events = probe.cgroup / "cgroup.events"

    def fail_final_record(state):
        if state.get("final_freeze_requested"):
            events.write_text("frozen 0\n")
            raise OSError("cannot save freeze request")
        write_journal(state)

    def acknowledge(seconds):
        sleep(seconds)
        if probe.clock.now > 18:
            events.write_text("frozen 1\n")
            probe.events.append("confirmed")

    monkeypatch.setattr(probe.hook, "_write_journal", fail_final_record)
    monkeypatch.setattr(probe.hook.time, "sleep", acknowledge)
    with pytest.raises(probe.hook.SetupCheckError, match="cannot save freeze request"):
        probe.run()
    assert probe.events == ["freeze", "thaw", "serve", "freeze", "confirmed"]
    assert [command for command, _ in probe.calls][-2:] == ["rm", "container"]

def _make_frozen_storage(directory, fixtures, fault):
    directory.mkdir(parents=True)
    key = Fernet.generate_key()
    (directory / "bench.key").write_bytes(key)
    path = directory / "bench.db"
    with closing(sqlite3.connect(path)) as database:
        database.executescript("""
            PRAGMA journal_mode=WAL;
            CREATE TABLE access_points (ip, enabled);
            CREATE TABLE device_configs (ip, config_json, config_hash, kind, deleted_at);
            CREATE TABLE switches (ip);
            CREATE TABLE cpe_cache (ip);
        """)
        devices = [(ip, 1) for ip in fixtures]
        if fault == "extra-device":
            devices.append(("192.0.2.254", 1))
        database.executemany("INSERT INTO access_points VALUES (?, ?)", devices)
        database.commit()
        database.execute("PRAGMA wal_checkpoint(TRUNCATE)")
        with closing(sqlite3.connect(path)) as reader:
            reader.execute("BEGIN")
            assert reader.execute("SELECT count(*) FROM device_configs").fetchone() == (0,)
            rows = []
            for ip, record in fixtures.items():
                clear = record.encode()
                if not rows and fault == "wrong-fixture":
                    clear = b"{}"
                rows.append((ip, Fernet(key).encrypt(clear).decode(), hashlib.sha256(clear).hexdigest()))
            if fault == "incomplete":
                rows.pop()
            if fault == "duplicate":
                rows.append(rows[0])
            database.executemany("INSERT INTO device_configs VALUES (?, ?, ?, 'poll', NULL)", rows)
            database.commit()
            frozen = directory.with_name("tmp")
            frozen.mkdir()
            for name in ("bench.db", "bench.db-wal", "bench.key"):
                shutil.copyfile(directory / name, frozen / name)
    return frozen


@pytest.mark.parametrize("fake_setup", [True], indirect=True)
@pytest.mark.parametrize("fault", [None, "incomplete", "wrong-fixture", "wrong-key", "duplicate",
                                   "extra-device", "corrupt-wal", "bench.db", "bench.db-wal",
                                   "bench.key", "symlink", "fifo", "oversize", "launch", "timeout", "cleanup"])
def test_frozen_storage_verdict_and_cleanup(measured_probe, monkeypatch, fault):
    from scripts.bench import storage_verifier

    probe = measured_probe
    hook = probe.hook
    fixtures = hook._fixture_records(100)
    frozen = _make_frozen_storage(probe.process / "root" / "source", fixtures, fault)
    if fault == "wrong-key":
        (frozen / "bench.key").write_bytes(Fernet.generate_key())
    if fault == "corrupt-wal":
        (frozen / "bench.db-wal").write_bytes(b"invalid WAL")
    if fault in hook.STORAGE_FILES:
        (frozen / fault).unlink()
    if fault in {"symlink", "fifo", "oversize"}:
        path = frozen / "bench.key"
        path.unlink()
        if fault == "symlink":
            path.symlink_to("../source/bench.key")
        elif fault == "fifo":
            os.mkfifo(path)
        else:
            path.write_bytes(b" " * 129)

    monkeypatch.setattr(hook.pwd, "getpwnam", lambda name: SimpleNamespace(pw_uid=1234, pw_gid=1234))
    monkeypatch.setattr(hook.os, "chown", lambda *args: None)
    extracted = []
    launched = False
    run = hook.subprocess.run
    temporary_directory = hook.tempfile.TemporaryDirectory

    @contextmanager
    def cleanup(*args, **kwargs):
        is_storage = kwargs.get("prefix") == "probe-storage-"
        with temporary_directory(*args, **kwargs) as directory:
            if is_storage:
                extracted.append(Path(directory))
            yield directory
        if fault == "cleanup" and is_storage:
            raise OSError("cleanup failed")

    def launch(args, **kwargs):
        nonlocal launched
        if args[0] != "/usr/bin/python3":
            return run(args, **kwargs)
        launched = True
        assert args == ["/usr/bin/python3", "-I", str(hook.VERIFIER)]
        assert kwargs["env"] == {} and kwargs["extra_groups"] == []
        assert kwargs["user"] == kwargs["group"] == 1234
        assert 0 < kwargs["timeout"] <= hook.STORAGE_SECONDS
        assert (probe.cgroup / "cgroup.freeze").read_text() == "1"
        directory = kwargs["cwd"]
        assert {p.name for p in directory.iterdir()} == set(hook.STORAGE_FILES)
        if fault == "launch":
            raise FileNotFoundError
        if fault == "timeout":
            raise subprocess.TimeoutExpired(args, kwargs["timeout"])
        try:
            storage_verifier.verify(directory, json.loads(kwargs["input"]))
        except (ValueError, OSError, sqlite3.DatabaseError, InvalidToken):
            raise subprocess.CalledProcessError(1, args) from None

    def complete_fixture_requests(client, records, served, deadline):
        assert records == fixtures
        served.update(records)

    monkeypatch.setattr(hook, "_fixture_records", lambda count: fixtures)
    monkeypatch.setattr(hook, "_serve_fixture", complete_fixture_requests)
    monkeypatch.setattr(hook.subprocess, "run", launch)
    monkeypatch.setattr(hook.tempfile, "TemporaryDirectory", cleanup)
    if fault is None:
        assert probe.run()["storage_verified"] is True
    else:
        with pytest.raises(hook.StorageCheckError):
            probe.run()
    assert launched == (fault not in {*hook.STORAGE_FILES, "symlink", "fifo", "oversize"})
    assert not probe.cgroup.exists()
    assert len(extracted) == 1 and not extracted[0].exists()


@pytest.mark.parametrize("fake_setup", [True], indirect=True)
def test_forged_valid_counts_fail_without_fetch_or_storage(measured_probe, monkeypatch):
    probe = measured_probe
    hook = probe.hook
    docker = hook._docker
    forged = {"configs": 100, "successful_fetches": 100, "stored_snapshots": 100,
              "retained_rss_mb": 0, "peak_rss_mb": 0, "allocation_growth_mb": 0}
    assert validate_memory_result(forged, 100) == forged

    def fake_stdout(end, operation, *args):
        result = docker(end, operation, *args)
        return json.dumps(forged) if operation == "start" else result

    monkeypatch.setattr(hook, "_docker", fake_stdout)
    with pytest.raises(hook.StorageCheckError, match="did not fetch"):
        probe.run()
    assert not probe.cgroup.exists()


@pytest.mark.parametrize("fake_setup", [True], indirect=True)
@pytest.mark.parametrize("fault", ["freeze", "identity"])
def test_storage_rechecks_candidate_identity_and_freeze(measured_probe, monkeypatch, fault):
    probe = measured_probe
    hook = probe.hook
    fixtures = hook._fixture_records(100)
    identity = ("a" * 64, probe.process, probe.cgroup, 9001)
    if fault == "freeze":
        (probe.cgroup / "cgroup.events").write_text("populated 1\nfrozen 0\n")
        monkeypatch.setattr(hook, "_identity", lambda *args: identity[1:])
    else:
        monkeypatch.setattr(hook, "_identity", lambda *args: (*identity[1:3], 9002))
    with pytest.raises(hook.StorageCheckError, match="identity or freeze changed"):
        hook._verify_storage(identity, fixtures, set(fixtures), 60)


@pytest.mark.parametrize("partial", [False, True])
def test_storage_tracks_complete_fixture_responses(measured_probe, partial):
    hook = measured_probe.hook
    records = hook._fixture_records(100)
    assert len(set(records.values())) == 100
    assert records["192.0.2.1"] != hook._fixture_records(100)["192.0.2.1"]
    served = set()
    left, right = socket.socketpair()
    with left, right:
        right.sendall(b"192.0.2.1")
        right.shutdown(socket.SHUT_WR)
        if partial:
            right.close()
        hook._serve_fixture(left, records, served, 60)
        if partial:
            assert not served
        else:
            left.shutdown(socket.SHUT_WR)
            with right.makefile("rb") as response:
                assert response.read().decode() == records["192.0.2.1"]
            assert served == {"192.0.2.1"}
