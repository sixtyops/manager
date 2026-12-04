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
