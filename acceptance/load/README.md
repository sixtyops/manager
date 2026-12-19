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
ACCEPTANCE_TARGET=rust ACCEPTANCE_START_COMMAND=/absolute/path/to/sixtyops-manager \
  ACCEPTANCE_RUST_LOAD=1 ACCEPTANCE_LOAD=1 ACCEPTANCE_LOAD_REPORT=/tmp/manager-load.jsonl \
  python -m pytest -v -s --tb=short acceptance/load
```

## Workload and limits

Manager runs in one process with local SQLite. The fleet has 2,000 Tachyon
TNA-301 access points across 20 sites. Each site has 100 access points.
The stress case uses the same mix at 10,000 devices across 100 sites.
The shared TLS fake serves one loopback address per identity.
Each fake GET includes a 2 ms delay.

| Check | Measurement and limit |
| --- | --- |
| CPU and memory | Two average CPU cores and 2 GiB peak Manager RSS at either fleet size. Measure CPU and wall time in the same observation window. Include CPU time from reaped curl children. |
| Health | Measure intervals between completed health polls. At 2,000 devices, require two completions per device during the window and include the gap to the first completion after the window. The p95 limit is 90 seconds. |
| Stop | Hold a fake AP's write response while a second job for that AP waits and another AP polls. Set Stop, then release the response or restart Manager with the write in flight. Require zero new permits and no additional device writes. Submit 16 writes after confirmation and 16 after restart. Require one audit refusal per request. |
