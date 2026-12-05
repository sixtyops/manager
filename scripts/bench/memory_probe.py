"""Measure config polling with synthetic configs and no network."""

import asyncio
import gc
import json
import os
import time
import tracemalloc

from updater import crypto
from updater import database as db
from updater.poller import NetworkPoller
from updater.vendors import init_vendors
from updater.vendors.tachyon import TachyonDriver
from updater.vendors.tachyon.client import TachyonClient


async def _connect(self):
    return True


async def _fixture(path, address):
    reader, writer = await asyncio.open_unix_connection(path)
    try:
        writer.write(address.encode("ascii"))
        writer.write_eof()
        await writer.drain()
        return await reader.read()
    finally:
        writer.close()
        await writer.wait_closed()


async def _curl(self, method, path):
    if method != "GET" or path != "/cgi.lua/config":
        raise RuntimeError("unexpected synthetic probe request")
    fixture = os.environ.get("SIXTYOPS_MEMORY_FIXTURE")
    if fixture:
        payload = await _fixture(fixture, self.ip)
        if not payload:
            raise RuntimeError("fixture response is missing")
        return 200, payload.decode("utf-8")
    config = {"network": {"interfaces": {}}, "system": {"name": self.ip}}
    return 200, json.dumps(config, separators=(",", ":"))


def _rss_mb():
    values = {}
    with open("/proc/self/status", encoding="ascii") as status:
        for line in status:
            if line.startswith(("VmRSS:", "VmHWM:")):
                key, value, _unit = line.split()
                values[key.rstrip(":")] = int(value) / 1024
    if set(values) != {"VmRSS", "VmHWM"}:
        raise RuntimeError("process RSS counters are unavailable")
    return values


async def main():
    count = int(os.environ["SIXTYOPS_MEMORY_CONFIG_COUNT"])
    if count not in (100, 200):
        raise ValueError("unsupported synthetic size")
    fixture = os.environ.get("SIXTYOPS_MEMORY_FIXTURE")
    if fixture:
        crypto._KEY_PATH = db.DB_PATH.with_suffix(".key")
        crypto.reset_cache()
    db.init_db()
    init_vendors()
    successful_fetches = set()
    TachyonDriver.connect = _connect

    async def successful_curl(self, method, path):
        status, payload = await _curl(self, method, path)
        if status == 200:
            successful_fetches.add(self.ip)
        return status, payload

    TachyonClient._curl = successful_curl
    addresses = [f"192.0.2.{index}" for index in range(1, count + 1)]
    for address in addresses:
        db.upsert_access_point(address, "synthetic-user", "synthetic-password")
    if len(db.get_access_points(enabled_only=True)) != count:
        raise RuntimeError("synthetic device count does not match the probe size")

    gc.collect()
    if fixture:
        # Keep the pre-poll read transaction open so snapshots stay in the WAL.
        with db.get_db() as reader:
            reader.execute("BEGIN")
            reader.execute("SELECT count(*) FROM device_configs").fetchone()
            if not await _fixture(fixture, "ready"):
                raise RuntimeError("fixture gate closed before measurement")
            await NetworkPoller().poll_all_configs()
            while True:
                time.sleep(60)

    with open("/proc/self/clear_refs", "w", encoding="ascii") as counters:
        counters.write("5\n")
    rss_before = _rss_mb()
    tracemalloc.start()
    alloc_before, _ = tracemalloc.get_traced_memory()
    try:
        await NetworkPoller().poll_all_configs()
        gc.collect()
        alloc_after, alloc_peak = tracemalloc.get_traced_memory()
    finally:
        tracemalloc.stop()
    rss_after = _rss_mb()
    with db.get_db() as connection:
        rows = connection.execute(
            "SELECT ip FROM device_configs WHERE deleted_at IS NULL"
        ).fetchall()
    stored = {row["ip"] for row in rows}
    if successful_fetches != set(addresses) or stored != set(addresses):
        raise RuntimeError("not every config fetch produced a stored snapshot")

    retained = max(0.0, rss_after["VmRSS"] - rss_before["VmRSS"])
    peak = max(retained, rss_after["VmHWM"] - rss_before["VmRSS"])
    allocation_growth = max(alloc_after, alloc_peak) - alloc_before
    print(json.dumps({
        "configs": count,
        "successful_fetches": len(successful_fetches),
        "stored_snapshots": len(stored),
        "retained_rss_mb": round(retained, 3),
        "peak_rss_mb": round(peak, 3),
        "allocation_growth_mb": round(allocation_growth / (1024 * 1024), 3),
    }, separators=(",", ":")))


asyncio.run(main())
