"""Read Manager process and runner counters from Linux procfs."""

import json
import os
import platform
import time
from pathlib import Path

CPU_CEILING_CORES = 2
RSS_CEILING_KIB = 2 * 1024 * 1024
PROC = Path("/proc")


def proc_field(path, key):
    with path.open() as contents:
        for line in contents:
            field, _, value = line.partition(":")
            if field.strip() == key:
                return value.strip()
    raise ValueError(f"Missing {key} in {path}")


def record(data):
    line = json.dumps(data, sort_keys=True)
    print(line, flush=True)
    if path := os.environ.get("ACCEPTANCE_LOAD_REPORT"):
        with Path(path).open("a") as report:
            report.write(line + "\n")


def runner():
    cpuinfo = PROC / "cpuinfo"
    cpu_key = "model name" if platform.machine() == "x86_64" else "CPU part"
    return {
        "server": os.environ.get("RUNNER_NAME", platform.node()),
        "platform": platform.platform(),
        "architecture": platform.machine(),
        "cpus": len(os.sched_getaffinity(0)),
        "cpu_model": proc_field(cpuinfo, cpu_key),
        "ram_kib": int(proc_field(PROC / "meminfo", "MemTotal").split()[0]),
        "cpu_ceiling_cores": CPU_CEILING_CORES,
        "peak_rss_ceiling_kib": RSS_CEILING_KIB,
    }


class ProcessMeter:
    def __init__(self, work_dir):
        children = PROC / "self" / "task" / str(os.getpid()) / "children"
        processes = [PROC / pid for pid in children.read_text().split()]
        matches = [process for process in processes if (process / "cwd").resolve() == work_dir]
        assert len(matches) == 1, "Expected one Manager process in the target workspace"
        self.process = matches[0]

    def start(self):
        self.start_ticks = self.cpu_ticks()
        self.started = time.monotonic()

    def cpu_ticks(self):
        stat = (self.process / "stat").read_text().rsplit(")", 1)[1].split()
        return sum(map(int, stat[11:15]))

    def result(self):
        ticks = self.cpu_ticks()
        end = time.monotonic()
        seconds = end - self.started
        cpu = (ticks - self.start_ticks) / os.sysconf("SC_CLK_TCK")
        rss = int(proc_field(self.process / "status", "VmHWM").split()[0])
        return end, {"wall_s": seconds, "cpu_s": cpu, "cpu_cores": cpu / seconds, "peak_rss_kib": rss}
