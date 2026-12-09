# Manager dev hardware acceptance

Run the offline refusal tests with `python -m pytest -v acceptance/hardware`.
The Tachyon fake needs loopback port 443. See the
[acceptance suite setup](../README.md#run-the-fake-device-tests). The offline stage
uses a local Manager process for inventory and records requests at the fake.
The fake rejects the config write from the selected dev case.
The live case skips by default and in CI.

For a named run, use the reviewed checkout and the private access files in the
[dev hardware SOP](../../docs/dev-hardware-validation.md). The bench wrapper
checks the dev hostname and holds the shared lock before pytest starts.

```sh
scripts/bench/run-readonly-bench.sh <full-commit-sha> --mode hardware-acceptance
```

In the private AP access file, set the existing AP address, device login, and
approved peers. Add these fields from the protected lab inventory:

- `AP serial` and `AP certificate SHA256` identify the lab AP. Use lowercase
  hex for the certificate fingerprint.
- `AP candidate version` selects the update build. The two starting banks
  must have distinct builds. The candidate must differ from both.
- `AP firmware artifacts` maps each of the three exact builds to a filename
  and approved SHA-256. Use JSON such as
  `{"1.2.3.4":["tna-30x-1.2.3-r4.bin","<sha256>"]}`.
  Register the approved files in Manager before the named run.

The fixture uses Manager dev inventory to select the AP. It matches the live
certificate and serial, checks the connected peer list, and verifies the
starting config against Manager's saved snapshot. The config case changes
the AP location and restores the snapshot. It uses the AP's dry-run API for
each config write.

The firmware case uses the lab-update lane's single-AP path in Manager.
The preview checks admission, the artifact digest, and the exact write
scope. Dispatch requires a matching stage dry run and rechecks the artifact.
The restore plan returns the AP to the original active build, loads the
original inactive build into its bank, and then returns to the original
active bank. Every flash uses one bank. Connected CPEs receive no writes.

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
matching reads of the expected state. If the window expires, the stage uses
the recovery budget to verify the starting state or a state in the saved restore
plan with two fresh matching reads. If a restore step exceeds its read-back
window, the stage uses the remaining recovery time to verify that step's
expected state before continuing. The stage repeats the admission and dry-run
checks before each restore write. If ownership, writer state, identity, or
scope is unknown, or if the audit fails, the stage stops and retains the
recovery record.

If the client disconnects during a pending change, the SSH holder keeps the
lock and its private recovery record at
`~/.local/state/sixtyops-bench/dev-hardware-recovery.jsonl` on the dev lock host.
Both updated bench lanes refuse a replacement holder while the record exists.
Use operator-led recovery to verify the writer and both firmware banks and
restore the starting config before clearing the record and releasing the lock.

Track the named Python and Rust live runs in
[#1101](https://github.com/sixtyops/manager/issues/1101).
