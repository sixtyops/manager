# Manager load gate

Run **Acceptance load** manually from GitHub Actions. The job runs on
`ubuntu-24.04` and uploads raw measurements as `manager-load.jsonl`.
The load cases require `ACCEPTANCE_LOAD=1` and Linux.

A nightly run is out of scope. The scheduled-job gate requires an alert when
there has been no successful run within a set time.
[Scheduled-job gate](https://github.com/isolson/agentic-processes/blob/master/docs/safety-and-bench-checks.md#scheduled-job-gate)

To run on an isolated Linux host with port 443 available, install the acceptance
dependencies and allow the test process to bind port 443. Use this command from
the repository root. The workflow allows 70 minutes for setup and tests.

```sh
ulimit -n 16384
ACCEPTANCE_TARGET=python ACCEPTANCE_LOAD=1 ACCEPTANCE_LOAD_REPORT=/tmp/manager-load.jsonl \
  python -m pytest -v -s --tb=short acceptance/load
```

## Workload and limits

Manager runs in one process with local SQLite. The fleet has 2,000 Tachyon
TNA-301 access points across 20 sites. Each site has 100 access points.
The stress case uses the same mix at 10,000 devices across 100 sites.
The shared TLS fake serves one loopback address per identity.
Each fake GET includes a 2 ms delay. One client updates a test site and
reads it back during the observation window.

| Check | Measurement and limit |
| --- | --- |
| CPU and memory | Two average CPU cores and 2 GiB peak Manager RSS at either fleet size. Measure CPU and wall time in the same observation window. Include CPU time from reaped curl children. |
| Health | Measure intervals between completed health polls. At 2,000 devices, require two completions per device during the window and include the gap to the first completion after the window. The p95 limit is 90 seconds. |
| Backups | Seed a Python backup aged 23 hours and 30 minutes for each device. Make scheduled backups due during the observation window. Require a new snapshot within 24 hours of the old timestamp. |
| Queue and polling | Require one held firmware candidate per identity in the preview. Allow up to four concurrent device health polls. |
| SQLite | Write and read back a site change during polling. Require each write within five seconds and zero SQLite busy or lock errors in the Manager log. |
| Stop | Hold a fake AP's write response while a second job for that AP waits and another AP polls. Set Stop, then release the response or restart Manager with the write in flight. Require zero new permits and no additional device writes. Submit 16 writes after confirmation and 16 after restart. Require one audit refusal per request. |

The two fleet sizes report the same counters. At 2,000 devices, the Python
run records the health budget miss and the missing Stop API as strict
expected failures. The 10,000-device case enforces the resource ceilings and
reports coverage, timing, queue, and contention results for capacity planning.

## Python 1.x baseline

The baseline ran Manager `1.5.0-dev1` from `6180c20` with Python 3.12.3.
The named server was `manager-load-1100`, an Ubuntu 24.04.5 ARM64 VM on an
Apple M4 Pro host. The VM had four vCPUs and 8,109,140 KiB of RAM.
These measurements predate the merged health and CPU measurement changes.
The fleet mix and CPU and memory ceilings match the workflow.

| Measurement | 2,000 devices | 10,000 devices |
| --- | ---: | ---: |
| Wall time (s) | 239.338978 | 1161.680948 |
| CPU time (s) | 244.67 | 1296.03 |
| Average CPU cores | 1.022274 | 1.115651 |
| Peak Manager RSS (KiB) | 99248 | 185428 |
| Devices with measured health intervals | 2000 | 7030 |
| p95 health interval (s) | 159.816501 | 595.740243 |
| Devices with refreshed backups | 2000 | 10000 |
| Longest interval between backups (s) | 84689.273662 | 85088.021243 |
| Held firmware candidates | 2000 | 10000 |
| Health status requests (total / peak concurrent) | 32000 / 4 | 136279 / 4 |
| Config requests (total / peak concurrent) | 6000 / 7 | 27034 / 6 |
| SQLite write samples | 44 | 180 |
| Longest SQLite probe write (s) | 0.189431 | 2.872447 |
| SQLite busy or lock errors | 0 | 0 |
| Device writes | 0 | 0 |

Both sizes stayed within the resource ceilings. The 2,000-device health
result was **FAIL** at 159.816501 seconds against the 90-second budget.
The test marks a p95 above the budget as an expected failure on Python.
[#1100](https://github.com/sixtyops/manager/issues/1100)

The 10,000-device stress run ended at the observation deadline. The p95 of
595.740243 seconds covers 7,030 devices with at least two health updates.
The run failed to measure health intervals for the full fleet. All 10,000
devices had a backup within 24 hours.

Python returned HTTP 404 for Stop. The write-permit count is unknown.
The test marks the missing Stop API as an expected failure on Python.
[#1074](https://github.com/sixtyops/manager/issues/1074)

A second VM replay returned a health p95 of 173.059548 seconds at 2,000
devices. All 2,000 devices reported health after the backup sweep.
The replay used 265.90 CPU seconds and 260.732767 wall seconds.
Peak Manager RSS was 98,020 KiB. The longest backup interval was
84,701.179095 seconds. The health and Stop tests recorded expected failures.
