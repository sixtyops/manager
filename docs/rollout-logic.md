# Scheduled rollout logic

## Automatic plans

**Key points:** Each automatic plan covers one resolved maintenance window.
The server derives candidates from current inventory and verified targets
when it previews the plan and again when it creates the rollout.

**Detail:** The YubiKey challenge binds the ordered device list, exact images,
versions, window, and cutoff. Manager saves this list so the operator can
authorize the exact plan. A change to the list requires a new plan and touch.
The first ramp (`ramp_ordinal == 1`) is strictly serial: one write and recovery
sequence at a time across the rollout. Post-soak windows (`ramp_ordinal >= 2`)
permit explicit bounded cross-site waves (`max_concurrent` in `1..=16`,
default `1`) with at most one active write per site. The executor
checks the stored cutoff before each start. At cutoff it holds pending devices
and lets active recovery finish. The next window derives candidates again
from inventory. It cannot reuse the prior window's plan or grant.

The preview shows a blocked reason for families under Firmware Hold. Manager
excludes those devices from approvals and from the plan. For Tachyon, Manager
uses the date in the vendor filename and the configured hold period
(`firmware_canary_hold_days`, 6 to 365 days, default 6). A successful update
can clear the hold early only when a verified AP or switch in that family
is online, has a fresh observation with no error, and still runs the target
version. Its latest attempt must have verified the exact image.

A failed device closes the window to new automatic plans. Cancelling the
rollout cannot reopen that window. Resolve the failed rollout before planning
another window. After cancellation, each failed device needs a newer verified
success on its exact image. A cutoff alone allows a new plan for a later window.

**Same-window resume of an existing held rollout (Shipped vs. Target):**
Today, `POST /api/firmware/rollouts/{id}/resume` accepts any `held` rollout
except `cutoff` or pending recovery and resets failed members to `pending`.
Under Target Slice W4c ([#1652](https://github.com/sixtyops/manager/issues/1652),
recorded in [#1646](https://github.com/sixtyops/manager/issues/1646)), Manager
narrows `/resume` fail-closed. Class A failures (including all switch/router
health holds) keep the rollout held for a later window. Only a verified Class B
tooling fault may resume inside the original window—at most once per rollout
per window—when all preconditions pass ([bounded same-window resume contract](design/manager-agent-wrapper.md#bounded-same-window-resume-contract)).
This never reopens a window to new automatic plans.

If inventory or targets change after plan creation, the preview still shows
the current window and groups. It blocks arming from the preview and omits
the old digest. Inspect the existing rollout before creating a new plan.
A preview does not revoke an existing grant.
