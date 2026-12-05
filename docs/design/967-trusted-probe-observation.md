# Trusted memory probe observation

## Slice 1. Host preflight and fixture gate

**Key points**

Run a trusted helper on every bench request before stopping the dev service.
Keep fixture responses disabled and freeze the candidate at a host deadline.
The existing memory result still uses the offline acceptance path.

**Detail**

Mount a root-owned static BusyBox executable read-only and run its sleep
applet with the probe's Docker isolation. Resolve the cgroup and read back
the memory and swap limits. Confirm that the freezer reports `frozen 1`.
Reset and read `memory.peak` through one file descriptor. Read both OOM
counters and the host RSS fields. Write `5` to the host process's
`clear_refs`. Require Docker to remove the helper while it is frozen.

Start the candidate with the same isolation and a restricted Unix fixture
socket. The host listens without accepting connections or sending bytes.
At the setup deadline, freeze the whole cgroup and confirm the freeze. Record
the container ID, cgroup path, host PID, and process start time. Keep the
candidate frozen through removal. Candidate output cannot move the deadline
or release fixtures.

### Setup container lifecycle

**Key points**

Use the same journal for the preflight helper and fixture setup, one at a
time. The controller holds its lock for the full request. The trusted hook
inherits the lock so recovery cannot race an interrupted controller's hook.

**Detail**

Journal writes sync `previous.tmp`, replace `previous.json`, and sync the
state directory. The controller syncs the directory again after it removes
`previous.json`.

| State | Write boundary and rule | Recovery action |
| --- | --- | --- |
| No setup record | Check that the reserved name is free. The controller writes the name, image ID, and run ID before it starts the hook. If the lookup or write fails, stop before create. | Start setup only after the name check and journal write succeed. |
| Create did not start | The controller deletes `previous.json` only on a confirmed launch failure or the hook's explicit no-create exit. Fail the request with the dev service running. | Run setup again on the next request. |
| Record written, create unconfirmed | `previous.json` holds the name and run identity before create. Keep that record on timeout, interruption, or invalid create response. An empty name lookup cannot rule out a late create. | Keep the record and block new requests. When Docker reports the name, check the full ID, name, image, and run label. Save the verified ID before removal. |
| Create returned an ID | The hook validates the full ID from Docker and saves it to `previous.json` before start or removal. If the write fails, stop without trying removal. | If the ID write did not take effect, use the unconfirmed-create path. If it took effect, use the saved ID. |
| Setup container started or frozen | The hook starts the container, writes the freeze request, and checks the freeze acknowledgement and identity. The saved ID stays in `previous.json`. A failed setup check blocks the request even if cleanup succeeds. | Use the saved ID to recover from an interruption during start, freeze, or a setup check. |
| Removal attempted | Keep the saved ID through `rm -f` and all cleanup checks. Require the removal response to match the ID. The hook also checks the name and the cgroup it resolved, if any. | If the name still exists, validate the identity before retrying removal. If the name is absent, check the saved ID before clearing the record. |
| Docker unavailable or identity differs | A failed lookup, a different container at the reserved name, or the saved ID still present without the reserved name leaves `previous.json` in place. Keep the dev service running. | Retry the checks when Docker is available. Leave a different or renamed container in place and block new requests until the conflict clears. |
| Removal confirmed | After Docker confirms that both the name and ID are absent, the controller deletes `previous.json`. A setup check failure still fails the request after cleanup. | If interrupted before the deletion persists, check both again. Once the record is gone, the next request can proceed. |

## Slice 2. Measured interval and final freeze

**Key points**

Use host deadlines and confirmed freezes as the measurement boundaries.
Keep cgroup memory and host process RSS as separate evidence.

**Detail**

While the candidate is frozen, reset the cgroup peak on a retained descriptor,
take the host RSS baseline, and reset the process high-water mark. Set a fixed
end deadline, thaw the candidate, and enable fixture responses. At the
deadline, stop responses and freeze the cgroup. Include the freeze latency
and read the final counters while frozen. Fail on early exit, a missing
counter, a freeze timeout, or an OOM event. Keep the cgroup frozen through
removal. The cgroup ceiling enforces the memory bound. Host RSS records
regression evidence.

## Slice 3. Storage verification and acceptance

**Key points**

Require all three slices to pass before publishing a trusted result.

**Detail**

While the candidate is frozen, read the disposable database and SQLite
journal within fixed size limits. Use an unprivileged host verifier to check
the exact device set. Decrypt each snapshot with the disposable key and
compare it with the fixture. The verifier runs independently of candidate code.

[#985](https://github.com/sixtyops/manager/issues/985) ·
[#986](https://github.com/sixtyops/manager/issues/986) ·
[#987](https://github.com/sixtyops/manager/issues/987)
