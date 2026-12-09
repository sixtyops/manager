"""Measure the north-star workload through Manager APIs and fake HTTPS."""

import os
import re
import sys
import time
from datetime import datetime, timezone
from math import ceil

import pytest

from acceptance.auth import complete_setup, login
from acceptance.fakes import serve_fake_devices

from .measure import CPU_CEILING_CORES, RSS_CEILING_KIB, ProcessMeter, record, runner
from .workload import FIRMWARE, HEALTH_WORKERS, Fleet, json_response

pytestmark = [
    pytest.mark.skipif(os.environ.get("ACCEPTANCE_LOAD") != "1", reason="Opt-in Linux load stage"),
    pytest.mark.skipif(sys.platform != "linux", reason="Requires Linux loopback and procfs"),
    pytest.mark.timeout(1_500),
]

HEALTH_LIMIT_S = 90
BACKUP_LIMIT_S = 86_400
DB_ERROR = re.compile(r"database (?:table is |schema is |is )?(?:locked|busy)|SQLITE_(?:BUSY|LOCKED)", re.I)


class HealthIntervalExceeded(AssertionError):
    pass


def stamp(value):
    result = datetime.fromisoformat(value)
    return result if result.tzinfo else result.replace(tzinfo=timezone.utc)


def percentile95(values):
    return sorted(values)[ceil(0.95 * len(values)) - 1] if values else None


def observe(client, fleet, deadline):
    previous = {}
    intervals = {}
    write_times = []
    probe_name = "Load contention probe"
    probe_id = json_response(client.post("/api/sites", data={"name": probe_name}))["id"]
    while True:
        aps = json_response(client.get("/api/aps", timeout=20))["aps"]
        for ap in aps:
            ip = ap["ip"]
            if ap["last_seen"] and not ap["last_error"]:
                seen = stamp(ap["last_seen"])
                if ip in previous and seen > previous[ip]:
                    elapsed = (seen - previous[ip]).total_seconds()
                    intervals[ip] = max(elapsed, intervals.get(ip, 0))
                previous[ip] = seen
        backups = json_response(client.get("/api/configs", timeout=20))["configs"]
        latest = {ip: stamp(backup["fetched_at"]) for ip, backup in backups.items()
                  if backup["id"] and backup["config_hash"] and backup["last_poll_status"] == "ok"
                  and not backup["last_poll_error"] and backup["config_hash"] != fleet.previous_hash
                  and stamp(backup["fetched_at"]) > fleet.previous_backup}
        probe = str(len(write_times))
        start = time.monotonic()
        response = client.put(f"/api/sites/{probe_id}", data={"name": probe_name, "location": probe}, timeout=20)
        assert json_response(response)["success"] is True
        write_times.append(time.monotonic() - start)
        sites = json_response(client.get("/api/sites", timeout=20))["sites"]
        assert next(site for site in sites if site["id"] == probe_id)["location"] == probe
        backup_finished = max(latest.values(), default=None)
        post_backup_count = sum(seen > backup_finished for seen in previous.values()) if backup_finished else 0
        complete = set(intervals) == set(latest) == fleet.ip_set and post_backup_count == len(fleet.ips)
        if complete or time.monotonic() >= deadline:
            break
        time.sleep(5)

    names = {site["id"]: site["name"] for site in sites}
    seen_sites = {ap["ip"]: names.get(ap["tower_site_id"]) for ap in aps}
    return {
        "health_devices": len(intervals),
        "post_backup_health_devices": post_backup_count,
        "p95_health_s": percentile95(list(intervals.values())),
        "backups": len(latest),
        "max_backup_interval_s": max(((date - fleet.previous_backup).total_seconds()
                                      for date in latest.values()), default=None),
        "inventory_matches_sites": seen_sites == fleet.sites,
        "sites_seen": len(set(seen_sites.values()) - {None}),
        "db_write_samples": len(write_times),
        "db_write_max_s": max(write_times),
    }


@pytest.mark.parametrize(("size", "window"), [
    pytest.param(2_000, 420, id="gate-2000", marks=pytest.mark.known_bug(
        reason="Python runs backups in the health loop and exceeds the 90 s budget under load.",
        issue="https://github.com/sixtyops/manager/issues/1070",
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
            meter = ProcessMeter(target.work_dir)
            try:
                fleet.seed(client)
                metrics = observe(client, fleet, time.monotonic() + window)
                queue = json_response(client.get("/api/scheduler/preview", timeout=30))
                rows = [row["ip"] for row in queue["devices"]
                        if row["needs_update"] and row["target_firmware"] == FIRMWARE and row["held"]]
                metrics["queue_depth"] = len(queue["devices"])
                metrics["queue_matches_inventory"] = (
                    len(rows) == metrics["queue_depth"] == size and set(rows) == fleet.ip_set
                )
                metrics["schedule_enabled"] = queue["schedule_enabled"]
            finally:
                resources = meter.result()
                record({"devices": size, **resources, "peak_requests": fleet.peak,
                        "requests": fleet.requests, "device_writes": fleet.device_writes})

    with (target.work_dir / "manager.log").open() as log:
        metrics["db_lock_errors"] = sum(bool(DB_ERROR.search(line)) for line in log)
    record({"devices": size, **metrics})
    assert resources["cpu_cores"] <= CPU_CEILING_CORES
    assert resources["peak_rss_kib"] <= RSS_CEILING_KIB
    assert fleet.device_writes == 0
    if size == 2_000:
        assert metrics["health_devices"] == size
        assert metrics["post_backup_health_devices"] == size
        assert metrics["backups"] == size
        assert 0 <= metrics["max_backup_interval_s"] < BACKUP_LIMIT_S
        assert metrics["inventory_matches_sites"]
        assert metrics["queue_matches_inventory"]
        assert metrics["schedule_enabled"] is False
        assert 0 < fleet.peak["health"] <= HEALTH_WORKERS
        assert fleet.requests["config"] >= size
        assert metrics["db_lock_errors"] == 0
        assert metrics["db_write_max_s"] <= 5
        if metrics["p95_health_s"] > HEALTH_LIMIT_S:
            raise HealthIntervalExceeded(f'p95 health interval {metrics["p95_health_s"]:.3f} s exceeds {HEALTH_LIMIT_S} s')
