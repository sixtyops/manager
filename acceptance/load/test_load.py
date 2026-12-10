"""Measure the north-star workload through Manager APIs and fake HTTPS."""

import os
import re
import sys
import time
from datetime import datetime, timezone

import httpx
import pytest

from acceptance.auth import complete_setup, login
from acceptance.fakes import serve_fake_devices

from .measure import CPU_CEILING_CORES, RSS_CEILING_KIB, ProcessMeter, record, runner
from .polls import Polls, check_poll_limit
from .workload import FIRMWARE, HEALTH_WORKERS, RUST_HEALTH_SLOTS, Fleet, all_aps, json_response

load_stage = pytest.mark.skipif(
    sys.platform != "linux" or os.environ.get("ACCEPTANCE_LOAD") != "1",
    reason="Opt-in Linux load stage",
)

HEALTH_LIMIT_S = 90
BACKUP_LIMIT_S = 86_400
DB_ERROR = re.compile(r"database (?:table is |schema is |is )?(?:locked|busy)|SQLITE_(?:BUSY|LOCKED)", re.I)


class HealthIntervalExceeded(AssertionError):
    pass


def stamp(value):
    result = datetime.fromisoformat(value)
    return result if result.tzinfo else result.replace(tzinfo=timezone.utc)


def await_initial_polls(fleet, timeout):
    deadline = time.monotonic() + timeout
    while time.monotonic() < deadline:
        with fleet.lock:
            if len(fleet.warmed) == len(fleet.ips):
                fleet.health_started.clear()
                break
        time.sleep(1)
    else:
        pytest.fail("Initial health sweep did not reach every device.")
    assert fleet.health_started.wait(90), "Health polling did not resume after warmup."


def await_poll_progress(fleet, since, timeout):
    deadline = since + timeout
    while True:
        with fleet.lock:
            seen = {ip for ip, _, finished in fleet.polls.completed if since <= finished < deadline}
        if seen == fleet.ip_set:
            return deadline
        if time.monotonic() >= deadline:
            pytest.fail(f"Health polling stalled for {len(fleet.ip_set - seen)} devices after observation.")
        time.sleep(1)


def observe(client, fleet, meter, window, warmup, target_name):
    write_times = []
    probe_id = None
    if target_name == "python":
        probe_name = "Load contention probe"
        probe_id = json_response(client.post("/api/sites", data={"name": probe_name}))["id"]
    await_initial_polls(fleet, timeout=warmup)
    backup_start = datetime.now(timezone.utc)
    meter.start()
    deadline = meter.started + window
    fleet.refresh_config.set()
    fleet.make_backups_due(client, backup_start, target_name=target_name)
    if target_name == "python":
        while deadline - time.monotonic() >= 10:
            probe = str(len(write_times))
            start = time.monotonic()
            response = client.put(f"/api/sites/{probe_id}", data={"name": probe_name, "location": probe}, timeout=5)
            assert json_response(response)["success"] is True
            write_times.append(time.monotonic() - start)
            sites = json_response(client.get("/api/sites", timeout=5))["sites"]
            assert next(site for site in sites if site["id"] == probe_id)["location"] == probe
            time.sleep(max(0, min(5, deadline - time.monotonic())))
    time.sleep(max(0, deadline - time.monotonic()))

    end, resources = meter.result()
    record({"devices": len(fleet.ips), **resources, "device_writes": fleet.device_writes})
    post_window_deadline = None
    if len(fleet.ips) == 2_000:
        post_window_deadline = await_poll_progress(fleet, since=end, timeout=window)
    with fleet.lock:
        metrics = fleet.polls.report(
            meter.started, end, fleet.ips, HEALTH_LIMIT_S,
            post_window_deadline=post_window_deadline,
        )
    record({"devices": len(fleet.ips), **metrics})
    backup_cutoff = datetime.now(timezone.utc)
    aps = all_aps(client)
    sites = json_response(client.get("/api/sites", timeout=20))["sites"]
    backups = (
        json_response(client.get("/api/configs", timeout=20))["configs"]
        if target_name == "python" else {}
    )
    latest = {}
    for ip, backup in backups.items():
        if (ip in fleet.ip_set and backup["id"] and backup["config_hash"]
                and backup["last_poll_status"] == "ok" and not backup["last_poll_error"]
                and backup["config_hash"] != fleet.previous_hash):
            fetched = stamp(backup["fetched_at"])
            if backup_start <= fetched <= backup_cutoff:
                latest[ip] = fetched
    names = {site["id"]: site["name"] for site in sites}
    seen_sites = {
        ap["ip"]: names.get(ap.get("tower_site_id", ap.get("site_id")))
        for ap in aps
    }
    return end, resources, {
        **metrics,
        "backups": len(latest),
        "max_backup_interval_s": max(((date - fleet.previous_backup).total_seconds()
                                      for date in latest.values()), default=None),
        "healthy_inventory": sum(bool(ap["last_seen"] and not ap["last_error"]) for ap in aps),
        "inventory_matches_sites": seen_sites == fleet.sites,
        "sites_seen": len(set(seen_sites.values()) - {None}),
        "db_write_samples": len(write_times),
        "db_write_max_s": max(write_times) if write_times else None,
    }


@load_stage
@pytest.mark.timeout(1_800)
@pytest.mark.parametrize(("size", "window"), [
    pytest.param(2_000, 420, id="gate-2000", marks=pytest.mark.known_bug(
        reason="Python exceeds the 90 s health interval budget under fleet load.",
        issue="https://github.com/sixtyops/manager/issues/1100",
        raises=HealthIntervalExceeded,
    )),
    pytest.param(10_000, 1_050, id="stress-10000"),
])
def test_load(target, admin_password, size, window):
    fleet = Fleet(size)
    record({"target": target.name, "devices": size, "sites": size // 100, "vendor": "Tachyon",
            "observation_limit_s": window, **runner()})
    with serve_fake_devices(fleet.handlers()), target.start(fake_device_ips=fleet.ips) as manager:
        with manager.client() as client:
            complete_setup(client, admin_password)
            login(client, "admin", admin_password)
            fleet.seed(client, target_name=target.name, db_path=target.db_path)
            meter = ProcessMeter(target.work_dir)
            end, resources, metrics = observe(
                client, fleet, meter, window, warmup=window, target_name=target.name,
            )
            if target.name == "rust":
                aps = all_aps(client)
                rows = [row["ip"] for row in aps]
                metrics["queue_depth"] = len(aps)
                metrics["queue_matches_inventory"] = (
                    len(rows) == size and set(rows) == fleet.ip_set
                )
                settings = json_response(client.get("/api/settings", timeout=30))
                metrics["schedule_enabled"] = settings["settings"]["schedule_enabled"] == "true"
            else:
                queue = json_response(client.get("/api/scheduler/preview", timeout=30))
                rows = [row["ip"] for row in queue["devices"]
                        if row["needs_update"] and row["target_firmware"] == FIRMWARE and row["held"]]
                metrics["queue_depth"] = len(queue["devices"])
                metrics["queue_matches_inventory"] = (
                    len(rows) == metrics["queue_depth"] == size and set(rows) == fleet.ip_set
                )
                metrics["schedule_enabled"] = queue["schedule_enabled"]

    with (target.work_dir / "manager.log").open() as log:
        metrics["db_lock_errors"] = sum(bool(DB_ERROR.search(line)) for line in log)
    record({"devices": size, **metrics})
    assert resources["cpu_cores"] <= CPU_CEILING_CORES
    assert resources["peak_rss_kib"] <= RSS_CEILING_KIB
    assert fleet.device_writes == 0
    health_slots = RUST_HEALTH_SLOTS if target.name == "rust" else HEALTH_WORKERS
    check_poll_limit(metrics["peak_health_polls"], health_slots)
    if size == 2_000:
        assert metrics["health_interval_devices"] == size, "Missing complete health intervals."
        if target.name == "python":
            assert metrics["backups"] == size
            assert 0 <= metrics["max_backup_interval_s"] < BACKUP_LIMIT_S
        assert metrics["healthy_inventory"] == size
        assert metrics["inventory_matches_sites"]
        assert metrics["queue_matches_inventory"]
        if target.name == "python":
            assert metrics["schedule_enabled"] is False
        assert metrics["db_lock_errors"] == 0
        if target.name == "python":
            assert metrics["db_write_max_s"] <= 5
        p95 = metrics["p95_health_s"]
        assert p95 is not None, "Missing health p95."
        if p95 > HEALTH_LIMIT_S:
            raise HealthIntervalExceeded(f"Health p95 {p95:.1f} s exceeds {HEALTH_LIMIT_S} s.")


def test_health_intervals_include_first_completion_after_window():
    polls = Polls()
    polls.completed = [
        ("ap", 179, 180),
        ("ap", 239, 240),
        ("ap", 429, 430),
        ("ap", 699, 700),
        ("late-ap", 499, 500),
        ("late-ap", 799, 800),
    ]

    metrics = polls.report(0, 420, ["ap", "late-ap"], HEALTH_LIMIT_S, post_window_deadline=840)

    assert metrics["health_completions"] == 2
    assert metrics["health_interval_devices"] == 1
    assert metrics["health_intervals"] == 2
    assert metrics["p95_health_s"] == 190


@load_stage
@pytest.mark.timeout(1_800)
@pytest.mark.parametrize("query", ["type=wireless,zones", "type=wireless%2Czones"])
def test_poll_limit_detects_overlapping_logins(query):
    fleet = Fleet(HEALTH_WORKERS + 1)
    start = time.monotonic()
    with serve_fake_devices(fleet.handlers()), httpx.Client(verify=False, trust_env=False) as client:
        for ip in fleet.ips:
            json_response(client.post(f"https://{ip}/cgi.lua/login"))
        for ip in fleet.ips:
            json_response(client.get(f"https://{ip}/cgi.lua/status", params={"type": "system"}))
            json_response(client.get(f"https://{ip}/cgi.lua/status?{query}"))

    metrics = fleet.polls.report(start, time.monotonic(), fleet.ips, HEALTH_LIMIT_S)
    assert metrics["health_completions"] == len(fleet.ips)
    with pytest.raises(AssertionError, match=f"Observed {len(fleet.ips)} concurrent device health polls"):
        check_poll_limit(metrics["peak_health_polls"], HEALTH_WORKERS)
