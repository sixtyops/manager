# Trusted probe observation

## Slice A: memory authority

**Key points:** The controller accepts kernel cgroup counters as the memory authority. RSS and candidate measurements are diagnostic. The hook sets `--memory-swap` equal to `--memory` and keeps `--network none`.

**Detail:** The controller creates each probe container with a fixed whole-run memory limit, swap disabled, and no external network. Docker owns container creation and removal. The trusted hook owns process launch and bounded output. The controller records the container name before launch. The hook checks the container ID before start. The controller removes the container during normal cleanup and recovery. Missing cgroup files, counters, or identity fail the probe. An OOM event fails the probe.

After start, the hook waits for `interval-start`, checks the container PID, and resolves its cgroup v2 directory. The directory name must contain the full container ID. The hook resets `memory.peak` and reads it back on the same open file descriptor. Linux resets the peak to current usage. The probe waits for the hook before polling. See the [Linux cgroup v2 documentation](https://docs.kernel.org/admin-guide/cgroup-v2.html#memory-interface-files).

The probe reports its diagnostics and emits `interval-end`. The hook reads the interval peak on the same descriptor and checks the whole-run OOM counters. It then lets the probe exit and checks Docker's OOM status. Missing evidence fails the run. The controller logs the cgroup peak in bytes. The published result keeps the existing diagnostics schema. Slice B provides independent proof of fetch and storage.

States are prepared, created, running, observed, and removed. Any transition without confirmed evidence fails closed. An unconfirmed create remains recorded for recovery. Cleanup failure prevents result publication.

## Slice B: fetch and storage proof

**Key points:** A trusted fixture server and verifier prove each config was fetched and stored.

**Detail:** The controller creates one restricted Unix socket for a run. The fixture server records each complete response and serves fresh unpredictable content with representative sizes. External network access stays disabled. Missing responses or duplicate/missing devices fail verification.

After polling, the controller freezes the candidate before verification. A trusted unprivileged verifier reads the disposable database and SQLite journal, decrypts snapshots with a disposable test key, and compares each snapshot with the fixture record. It never imports candidate code. Missing database, journal, key, or matching snapshot fails closed. Candidate stdout and counts are diagnostic only.

States are socket-ready, serving, frozen, verifying, verified, and closed. The controller owns socket and freeze boundaries; the verifier owns read-only database checks. Failure or incomplete evidence prevents publication. Keep each slice near 400 non-test lines. Do not add hardware, credentials, workflow publication, release changes, or a generic framework.
