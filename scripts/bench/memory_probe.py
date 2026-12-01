"""Measure candidate config polling with synthetic configs and no network."""

import asyncio
import gc
import json
import os
import tracemalloc

from updater import database as db
from updater.poller import NetworkPoller
from updater.vendors import init_vendors
from updater.vendors.tachyon import TachyonDriver
from updater.vendors.tachyon.client import TachyonClient


async def connect(self):
    return True


async def curl(self, method, path):
    if method != "GET" or path != "/cgi.lua/config":
        raise RuntimeError("unexpected synthetic probe request")
    config = {"network": {"interfaces": {}}, "system": {"name": self.ip}}
    return 200, json.dumps(config, separators=(",", ":"))


async def main():
    count = int(os.environ["SIXTYOPS_MEMORY_CONFIG_COUNT"])
    if count not in (100, 200):
        raise ValueError("unsupported synthetic size")
    db.init_db()
    init_vendors()
    TachyonDriver.connect = connect
    TachyonClient._curl = curl
    for index in range(1, count + 1):
        address = f"192.0.2.{index}" if index <= 100 else f"198.51.100.{index - 100}"
        db.upsert_access_point(address, "synthetic-user", "synthetic-password")
    if len(db.get_access_points(enabled_only=True)) != count:
        raise RuntimeError("synthetic device count does not match the probe size")
    poller = NetworkPoller()
    gc.collect()
    tracemalloc.start()
    def rss_values():
        values = {}
        for line in open("/proc/self/status", encoding="ascii"):
            if line.startswith(("VmRSS:", "VmHWM:")):
                key, value, _unit = line.split()
                values[key.rstrip(":")] = int(value) / 1024
        if set(values) != {"VmRSS", "VmHWM"}:
            raise RuntimeError("process RSS counters are unavailable")
        return values

    before_rss = rss_values()["VmRSS"]
    before_alloc, _ = tracemalloc.get_traced_memory()
    await poller.poll_all_configs()
    gc.collect()
    _, peak_alloc = tracemalloc.get_traced_memory()
    after = rss_values()
    tracemalloc.stop()
    retained = max(0, after["VmRSS"] - before_rss)
    peak = max(retained, after["VmHWM"] - before_rss,
               (peak_alloc - before_alloc) / (1024 * 1024))
    print(json.dumps({"retained_rss_mb": round(retained, 3),
                      "peak_rss_mb": round(peak, 3)}, separators=(",", ":")))


asyncio.run(main())
