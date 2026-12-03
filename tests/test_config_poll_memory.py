import asyncio
import gc
import hashlib
import json
import subprocess
import sys
import tracemalloc
from pathlib import Path

import pytest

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


@pytest.fixture
def fake_probe_docker(monkeypatch, tmp_path):
    from scripts.bench import memory_probe_contract

    monkeypatch.setitem(sys.modules, "memory_probe_contract", memory_probe_contract)
    from scripts.bench import controller_hook

    docker = tmp_path / "docker"
    calls = tmp_path / "calls"
    docker.write_text(f"#!{sys.executable}\n" + """
import json
import subprocess
import os
import sys
import time
from pathlib import Path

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
        print(json.dumps({
            "configs": count, "successful_fetches": count, "stored_snapshots": count,
            "retained_rss_mb": 0, "peak_rss_mb": 1, "allocation_growth_mb": 1,
        })[:-1] + (', "configs": 100}' if mode == "duplicate" else "}"))
elif args == ["rm", "-f", cid]:
    if mode == "rm_failure":
        sys.exit(1)
    if mode != "rm_unconfirmed":
        print(cid)
else:
    raise AssertionError(args)
""")
    docker.chmod(0o700)
    monkeypatch.setattr(controller_hook, "DOCKER", str(docker))
    return controller_hook, calls


@pytest.mark.parametrize("count", [100, 200])
def test_hook_runs_both_offline_modes(fake_probe_docker, monkeypatch, count):
    hook, calls = fake_probe_docker
    monkeypatch.setenv("FAKE_PROBE_MODE", "success")
    monkeypatch.setenv("FAKE_PROBE_COUNT", str(count))
    run_id = "b" * 32
    digest = "sha256:" + "c" * 64
    result = hook._run_probe(digest, run_id, f"bench-{run_id}-memory-{count}", count)
    assert result["configs"] == count
    create, start, remove = map(json.loads, calls.read_text().splitlines())
    assert create[-2:] == [hook.IMAGE + "@" + digest, "-"]
    assert f"SIXTYOPS_MEMORY_CONFIG_COUNT={count}" in create
    assert start == ["start", "-ai", "a" * 64]
    assert remove == ["rm", "-f", "a" * 64]


@pytest.mark.parametrize(("mode", "error"), [
    ("stall", TimeoutError),
    ("overflow", ValueError),
    ("duplicate", ValueError),
    ("empty", ValueError),
    ("no_id", ValueError),
    ("rm_failure", subprocess.CalledProcessError),
    ("rm_unconfirmed", RuntimeError),
])
def test_hook_fails_closed(fake_probe_docker, monkeypatch, mode, error):
    hook, calls = fake_probe_docker
    monkeypatch.setenv("FAKE_PROBE_MODE", mode)
    monkeypatch.setenv("FAKE_PROBE_COUNT", "100")
    monkeypatch.setattr(hook, "PROBE_LIMIT", 2)
    monkeypatch.setattr(hook, "CLEANUP_RESERVE", 1)
    run_id = "b" * 32
    with pytest.raises(error):
        hook._run_probe("sha256:" + "c" * 64, run_id, f"bench-{run_id}-memory-100", 100)
    operations = [json.loads(line)[0] for line in calls.read_text().splitlines()]
    assert operations == (["create"] if mode == "no_id" else ["create", "start", "rm"])
