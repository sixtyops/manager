# Manager dev hardware acceptance

Run the offline refusal tests with `python -m pytest -v acceptance/hardware`.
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
- `read` obtains a fresh device state and verifies hardware identity. The
  stage saves and verifies the backup through Manager's config history API.
- `expected_states` returns the states after the config write and single-bank
  firmware write, plus one state per firmware rollback step. Each step uses
  its own dry run, write, and read-back. `prepare_restore` verifies and saves
  the backup reference, starting state, and rollback plan before any dispatch.
- `dry_run` validates the exact change without dispatch and reports all
  possible targets. `write` enforces the same plan and lease at dispatch.
  Return `WriteResult.APPLIED` or `WriteResult.FAILED` only after the writer
  has stopped. An unknown outcome blocks further writes.
- `record` writes fixed status fields to the private bench audit. Keep the
  write intent until read-back and writer status resolve it. Do not log
  addresses, credentials, config contents, or raw responses.

The firmware wire-up depends on the lab-update lane in
[#1048](https://github.com/sixtyops/manager/pull/1048) and needs a firmware
dry run and verified bank restore. The current lane can include AP children.
The first case admits single-device plans only. Check the private recovery
record before resuming after an uncertain write or restore. The stage has
offline coverage. Python and Rust still need named live runs.
