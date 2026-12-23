# One right way to keep a Tachyon fleet current

> **Status:** Legacy v1 safety contract (2026-09-30). [Manager North Star v3](north-star.md) supersedes the Tachyon-only scope for Manager 2.0 multi-vendor work, and [scheduled rollout logic](rollout-logic.md) documents current Rust 2.0 queue behavior. The bottom gaps table preserves historical v1 Python backlog context.

**Key points:** Manager owns update safety. The operator chooses when and how
fast. "Keep my fleet current" is the primary action. The queue behavior shipped in [PR #715](https://github.com/sixtyops/manager/pull/715) and follow-up PRs. The operator set this direction on 2026-09-30.

**Detail:** Manager is a standalone product (Tachyon-only in v1; multi-vendor in [North Star v3](north-star.md)). Use Manager's
data and the device APIs it calls for every design and safety check. Do not
require an outside system.

## Built-in behavior

Use [scheduled rollout logic](rollout-logic.md) for the current queue, admission, and recovery behavior.

**Target behavior:** The rules below describe the intended contract. They are not all shipped.

**Key points:** Every update uses one engine. Safety gates have no off switch.

**Detail:** Discover devices from one device or a subnet. Match hardware identity,
then learn the AP/SM tree, switch ports, PoE links, and LLDP where supported.
Keep credentials private. Show target firmware and fleet health in one glance.
Use existing UI components. Remove options and screens that do not support this
task. Give a short, tested recovery step when a device fails.

Before queue work, save and show its risk statement: devices and firmware,
worst case, tested limits, rollback evidence, and untested models or firmware.
Run scheduled work only with proven rollback and passing gates. Give the
operator a Stop action before and during a device sequence. Stop prevents new
writes; it does not interrupt a flash. Ask for approval only for no rollback,
the first run of a new firmware family, a sole path to other devices, or a policy
exception. Approval covers that plan only. It cannot bypass a failed gate.

Derive an ordered queue from current inventory. Run CPEs, then APs, then
switches, with one device write and recovery sequence at a time. Persist each
window cutoff. Stop new starts at cutoff, finish active recovery, and continue
remaining devices in a later window. Before every device write, verify a fresh,
restorable backup and commit a fresh config snapshot. Enforce
Firmware Hold, weather, clock, artifact, and maintenance-window gates. Use
single-bank scheduled writes. After each update, verify version, CPE
re-association, and RSSI. Use bounded reported peer-return checks and reported
CPE `eth0` link-up when it was up before reboot. Do not infer customer traffic
from bridge learning or byte counters.

Update children before parents. A management path waits for required downstream
devices to pass. Unknown, stale, or conflicting topology blocks an automatic
parent update.
Stop the entire window on the first failed safety gate or device check.
Do not resume an impacting or uncertain failure (Class A) in that window.
A gate block before a write is a hold, not an outage. Never start another
device write until the prior device passes every recovery check. Canary/soak
(`ramp_ordinal == 1`) is strictly serial, limiting a halted serial step to one
device; post-soak waves (`ramp_ordinal >= 2`) bound concurrent exposure to at
most one active write per site (`max_concurrent` in `1..=16`). Under Target
Slice W4c ([#1652](https://github.com/sixtyops/manager/issues/1652), recorded
in [#1646](https://github.com/sixtyops/manager/issues/1646)), same-window
resume is capped at one resume per rollout per window—distinct from the count
of affected devices in a held wave—and is permitted only when every failed
member in the held wave independently qualifies as a verified Class B tooling
fault and every precondition passes; any Class A or unresolved member blocks
resume, and any second hold closes the window until operator resolution before
a later window can derive a new automatic plan
([bounded same-window resume contract](design/manager-agent-wrapper.md#bounded-same-window-resume-contract)).
"How fast" changes pacing within these limits, not concurrent exposure.
Manual proof uses the same gates and records an explicit Hold exception.

Send one immediate FAIL message with an audible escalation. Send one PASS
summary per window, one daily "Decided today" list with undo for reversible
decisions, and one weekly digest. Use fixed templates and named fields.
Undo never means reversing a flash without recovery checks. Routine success
does not interrupt. Save the risk statement, gate inputs and results, device
results, notifications, and operator actions. Failure delivery must survive restart.

Every engine or driver change needs real Tachyon bench proof on the exact PR
head before merge. Unit tests do not prove device behavior. Only the operator names
bench devices. Only the operator merges after independent and shared
review, CI, sign-off and all other [merge gates](peer-operations-sop.md#review-merge-and-development-release-gates)
pass on the current head. A merge grants no release or deployment authority.
Keep the Treehouse production fleet out of scope.

Each [collaborator](../AGENTS.md#octopus-collaborators) claims one sub-issue and does the work,
including review fixes and delivery checks. `agentd` is the only PR scheduler.

## Gaps, in priority order (historical v1 record)

**Key points:** Close outage risks before adding convenience. Keep each change small.

**Detail:** This table records the original v1 Python (`app.py`, `tachyon.py`, `poller.py`) gap ranking from 2026-09-30. Manager 2.0 replaced those Python modules with the Rust service in `rust/src/`; see [North Star v3](north-star.md#delivery-order-vertical-slices) for current Manager 2.0 delivery slices.

| Rank | Gap and user impact | Code or plan to reuse |
|---|---|---|
| 1 | Failures can spread. Snapshot and smoke errors can pass; concurrent writes can fail together. Stop rules must cover every gate and the whole window. | `app.py`: `_update_single_device`, `run_update_job`; [safety defaults](https://github.com/sixtyops/manager/issues/380); [halt](https://github.com/sixtyops/manager/issues/339) |
| 2 | Recovery is not proven. Backup freshness, rollback evidence, and AP traffic recovery need mandatory checks. Hardware CI can skip missing inputs. | `tachyon.py`; [hardware gate](https://github.com/sixtyops/manager/issues/330); [bench baseline](https://github.com/sixtyops/manager/issues/381) |
| 3 | A parent update can isolate unfinished devices. Existing order covers AP/SM roles and powered APs, not every management and traffic path. | `poller.py`; [topology batches](https://github.com/sixtyops/manager/issues/306) |
| 4 | Operators lack a saved risk decision and reliable attention rules. Completion notices and history do not provide the full contract above. | [completion events](https://github.com/sixtyops/manager/issues/302); [evidence log](https://github.com/sixtyops/manager/issues/387) |
| 5 | Setup and safety options cost operator time. UI docs permit safety overrides; rollout docs permit deferral and concurrent exposure that conflict with this target. | [setup guidance](https://github.com/sixtyops/manager/issues/127); `ui-principles.md`; `rollout-logic.md` |

Execution follows [the safety delivery epic](https://github.com/sixtyops/manager/issues/413)
within [the existing roadmap](https://github.com/sixtyops/manager/issues/316).
Keep identity, artifact integrity, bridge compatibility, and security work.
Park broad extraction and revenue work until the safe update path works.
Follow-up doc changes must align North Star, rollout, UI, and hardware guidance
with this contract. They must distinguish target behavior from shipped behavior.

The design applies measured promotion and automatic stops from
[Google SRE](https://sre.google/workbook/canarying-releases/) and
[Argo Rollouts](https://argo-rollouts.readthedocs.io/en/stable/features/analysis/).
Bench evidence must establish the recovery limits for physical radio devices.
