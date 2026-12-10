# Manager dev hardware acceptance

Run the offline refusal tests with `python -m pytest -v acceptance/hardware`.
The Tachyon fake needs loopback port 443. See the
[acceptance suite setup](../README.md#run-the-fake-device-tests). The offline suite
uses a local Manager process and records requests at the fake. The named hardware
cases skip by default and in CI.

For a named run, fetch `origin/main` and invoke the wrapper from a trusted
merged main checkout. Run it from the root of the clean checkout under test.
The wrapper refuses differences in the bench code or pytest hooks and runs
the live controller from the merged main archive. Set
`SIXTYOPS_BENCH_PYTHON` to the absolute path of a trusted Python with the
test dependencies installed outside the checkout. Use the private access
files from the [dev hardware SOP](../../docs/dev-hardware-validation.md).

The owner must reserve the AP in the private AP access file for the named run.
Set `AP owner reservation: <AP IP> <AP serial> <run-name>` with one space
between values. Use the values from `AP IP` and `AP serial` in that file.
Confirm that all manual pushes and rollbacks on the AP are complete.
Exclude new manual pushes and rollbacks through restore and read-back,
including operator-led recovery if needed. Pass the run name as
`--owner-reservation`.

The wrapper checks the reservation before SSH. The adapter checks it before
connecting and before each config POST. The journal records the run name
and AP before dispatch.
The bench refuses active firmware jobs, running config enforcement, or an
unavailable writer check.

```sh
<trusted-main>/scripts/bench/run-readonly-bench.sh <full-commit-sha> \
  --mode hardware-acceptance --owner-reservation <run-name>
```

In the private AP access file, set the AP address and device login. Set
`AP serial` and `AP certificate SHA256` from the protected lab inventory.
Use lowercase hex for the certificate fingerprint.

The config case selects the AP from Manager dev inventory. The adapter uses
the lab-update lock challenge and verifies the AP certificate and serial.
It matches the IP addresses and radio MACs of live peers to the AP's CPEs in
Manager inventory. It checks that Manager can fetch each CPE's config and saves
the witness identities in the recovery record. The AP is the only device
that receives a config write.

The adapter checks the starting config against Manager's saved snapshot.
It changes the AP location through the Tachyon config API. It sends the exact
dry-run payload for each write and restores the starting config. It rechecks
scope and writer state after the dispatch audit and before each config write.
After each write and restore, two consecutive reads must confirm the same
CPEs on the same AP and a fresh management read for each CPE. The restore
read-back must also confirm the starting config hash, active bank, and both
bank builds.

The Python firmware case has a strict expected failure. Its update API lacks
an AP-only dry run and a verified two-bank restore plan. The adapter refuses
firmware dispatch. The named Rust run needs to prove an AP-only dry run, the
exact build change, and restoration of both builds and the active bank.

## Deadlines and lock ownership

The stage allows 10 minutes per write, 10 seconds per device read, 1 minute
per read-back window, and 30 minutes for recovery after each forward write.
Preflight and audit groups have 30-second limits. The live test has a two-hour
limit. Run the stage on the main thread of a POSIX process. The adapter must
honor the supplied monotonic deadlines for planning, dry runs, reads, and
writes. Pass the remaining budget to subprocess and network calls. A local
timeout leaves any remote write pending.

Before dispatch, the lock holder must bind the durable write intent to the
exact change and pin the lock for read-back and recovery. Keep ownership if
the client times out or exits. If the holder dies, the durable recovery record
must block any replacement holder from dispatching. A fixed sleep or expired
lease cannot clear that record. Release the pending reservation after proof
of writer settlement and starting state, or after operator-led recovery.
Only the current holder can close the recovery record. Keep the same
reservation across all restore steps. If the adapter cannot
supply these guarantees, `ready` must fail.

After a settled write, the stage retries unavailable reads and seeks two
matching reads of the expected state. A missing witness has one minute to
return and pass both reads. If an AP with witnesses fails read-back, the stage
stops and keeps the recovery record and lock. For an AP without witnesses,
the stage can use the recovery budget to verify a state in the saved restore
plan with two fresh matching reads. The stage repeats admission and dry run
before each restore write. An unknown or reparented peer, lost ownership,
uncertain writer state, or failed audit stops the stage immediately.

If the client disconnects during a pending change, the SSH holder keeps the
lock and its private recovery record at
`~/.local/state/sixtyops-bench/dev-hardware-recovery.jsonl` on the dev lock host.
Both updated bench lanes refuse a replacement holder while the record exists.
Use operator-led recovery to verify the writer and both firmware banks and
restore the starting config before clearing the record and releasing the lock.

Track the named Python and Rust live runs in
[#1101](https://github.com/sixtyops/manager/issues/1101).
