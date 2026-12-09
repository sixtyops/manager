# Manager dev hardware acceptance

Run the offline refusal tests with `python -m pytest -v acceptance/hardware`.
The Tachyon fake needs loopback port 443. See the
[acceptance suite setup](../README.md#run-the-fake-device-tests). The offline stage
uses a local Manager process for inventory and records requests at the fake.
The fake rejects the config write from the selected dev case.
The live case skips by default and in CI.

For a named run, use the host, private access source, and existing lock in the
[dev hardware SOP](../../docs/dev-hardware-validation.md). The trusted bench
must supply the `manager_dev_bench` pytest fixture. Set
`ACCEPTANCE_DEV_HARDWARE=1` in that runner and select
`acceptance/hardware/test_live.py`. The fixture must deliver these operations:

- `ready` confirms capabilities and checks for unresolved recovery records.
  `has_lock(path)`, `idle`, and `approved` confirm ownership of the existing
  lock, writer state, and protected lab scope. Device addresses come from
  Manager dev. The stage requires automatic changes to be off.
- `read` obtains a fresh device state and verifies hardware identity. Report
  transport failures with `OSError`. Reject unknown identity or scope. The
  stage saves and verifies the backup through Manager's config history API.
- `expected_states` returns the states after the config write and single-bank
  firmware write, plus one state per firmware rollback step. `prepare_restore`
  verifies and saves the backup reference, starting state, and rollback plan.
- `dry_run` validates the exact change without dispatch and reports all
  possible targets. `write` enforces that plan and lock ownership at dispatch.
  Return `WriteResult.APPLIED` or `WriteResult.FAILED` only with proof that the
  writer has stopped and the lock holder still owns the write.
- `record` returns `True` after it saves the status to the private bench audit.
  Keep the write intent open until the stage records `starting state verified`.
  Do not log addresses, credentials, config contents, or raw responses.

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

## Pending

- Connect the bench adapter to the lab-update lane and its active-jobs API
  after [#1048](https://github.com/sixtyops/manager/pull/1048) merges. Verify
  single-device dispatch, the firmware dry run, and restore of both banks.

Track the adapter and the named Python and Rust live runs in
[#1101](https://github.com/sixtyops/manager/issues/1101).
