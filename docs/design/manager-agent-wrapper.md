# Manager 2.0 agent-supervised wrapper architecture

> **Status:** Target design, recorded under operator direction in [#1646](https://github.com/sixtyops/manager/issues/1646) (2026-12-18).
> **Scope:** Optional firmware notice intake, advisory pre-rollout vetting, live maintenance-window supervision, and fail-closed narrowing of same-window resume for Manager 2.0.

---

## Summary

**Key points.** This architecture is additive-only and removes no existing Manager capability. Keep `sixtyops-manager` as the standalone deterministic safety core, live config backup authority, and web arming console. Add an optional external agent wrapper that watches firmware lifecycle events over `sixtyops-manager mcp`. Preserve physical hardware YubiKey arming, server-resolved maintenance windows, cutoffs, Global Stop, Manager's own authoritative alerts, and full operator merge, bench, and release gates.

**Detail.** Manager 2.0 stays the single source of truth for device state, encrypted config backups, firmware artifacts, admission gates, YubiKey grants, and audit logs. Treehouse Ops relies on Manager's config backup pipeline and read APIs (`rust/src/snapshots/`, `GET /api/configs/{ip}`, `GET /api/configs/{ip}/latest`, and MCP `get_device_backup_latest` / `list_device_backups`) for its `live = source of truth` system. Every wrapper slice must preserve that backup pipeline and its read contracts.

The external agent wrapper is an **optional integration** (matching the Standalone principle in [north-star.md](../north-star.md)). A missing, offline, or crashed watcher never gates, unblocks, or delays Manager dispatch. Manager's own alert delivery ([one-right-way.md](../one-right-way.md) and off-box RFC 5424 audit syslog) stays authoritative; wrapper Signal notifications are additive. The wrapper runs two loops outside Manager:

1. **Release intake watcher:** triggers on newly discovered vendor firmware notices, reviews release notes for security and performance changes, checks vendor and WISP forums for version-specific issues, stores an advisory triage summary, and notifies the operator on Signal.
2. **Maintenance window watcher:** wakes at every maintenance window start (`start_utc_ms`), even when no rollout is armed, tracks active rollouts and replays missed outcomes across restarts, escalates Class A failures immediately on Signal, and opens a tested PR plus Signal notice for verified Class B tooling faults.

---

## Shipped vs. target

| Capability | Status | Location |
|---|---|---|
| Encrypted config backups and readouts (`live = source of truth` for Treehouse Ops) | Shipped (preserved) | `rust/src/snapshots/`, `rust/src/mcp/` |
| Vendor firmware discovery (`tachyon`, `cambium`, `wave`) | Shipped | `rust/src/firmware/sources/` |
| Scheduled rollout engine, YubiKey arming, and window cutoff | Shipped | `rust/src/firmware/rollout/`, `rust/src/arming/`, `rust/src/windows/` |
| Global Stop | Shipped | `rust/src/stop/` |
| Same-window rollout resume (`POST /api/firmware/rollouts/{id}/resume`) | Shipped (unbounded except `cutoff` and pending recovery) | `rust/src/firmware/rollout/mod.rs`, `rust/src/firmware/rollout/web.rs` |
| Thin read-only/planning stdio MCP server (`sixtyops-manager mcp`) | Shipped | `rust/src/mcp/` |
| Scoped wrapper read permission, durable firmware-notice cursor, and advisory triage readouts | Target | Slice W2 ([#1648](https://github.com/sixtyops/manager/issues/1648)) |
| Optional external release intake watcher and Signal notifications | Target | Slice W3 ([#1649](https://github.com/sixtyops/manager/issues/1649)) |
| Structured halt-evidence persistence and MCP readouts | Target | Slice W4a ([#1650](https://github.com/sixtyops/manager/issues/1650)) |
| Verified late-recovery readback reconciliation | Target | Slice W4b ([#1651](https://github.com/sixtyops/manager/issues/1651)) |
| Fail-closed narrowing of `/resume` (Class B gate + fresh YubiKey touch) | Target | Slice W4c ([#1652](https://github.com/sixtyops/manager/issues/1652)) |
| Optional external maintenance window watcher and Class B PR workflow | Target | Slice W5 ([#1653](https://github.com/sixtyops/manager/issues/1653)) |
| End-to-end authorized dev bench validation drill | Target | Slice W6 ([#1654](https://github.com/sixtyops/manager/issues/1654)) |

---

## System boundaries

```mermaid
flowchart LR
    Vendor["Vendor Firmware Sources & Forums"] --> Sources["Manager Firmware Sync"]
    Sources --> Notice["Durable Notice Feed (MCP)"]
    Notice --> Intake["Release Intake Watcher (Optional External Runtime)"]
    Vendor --> Intake
    Intake --> Signal["Signal Operator Alerts (Additive)"]
    Signal --> Human["Human Operator + Hardware YubiKey"]
    Human --> UI["Manager Web UI (Pin, Preview, Arm, Resume)"]
    UI --> Core["Manager Rust Safety Core (Window, Cutoff, Executor, Audit)"]
    Core --> Live["Live Rollout & Audit Readouts (MCP)"]
    Live --> Watcher["Maintenance Window Watcher (Optional External Runtime)"]
    Watcher --> Signal
    Watcher --> PR["Tested PR (CI + Independent Review + Bench + Release)"]
    PR --> Human
```

### Ownership split and strict boundaries

| Component | Owns | Must never do |
|---|---|---|
| **Manager Rust core + web UI** | Device polling, encrypted config backups, vendor firmware discovery, artifact verification, Firmware Hold, Weather/NTP guards, topology ordering, YubiKey arming, window/cutoff enforcement, intent-before-dispatch, readback recovery, hash-chained audit log, authoritative alerts, MCP readouts. | Spawn autonomous code-editing agents; depend on an external watcher to dispatch or enforce safety gates; bypass YubiKey arming, window cutoffs, or Global Stop. |
| **External agent wrapper (optional)** | Watching firmware notices; reading security and performance release notes; checking forums for version-specific issues; recording advisory triage notes; sending additive Signal alerts; waking at `start_utc_ms`; monitoring rollout progress; diagnosing halts; opening peer-compliant PRs for verified Class B bugs. | Access raw SQLite, `SecretStore`, or radio IPs directly; hold Admin or Operator credentials; call any write/control route listed below; trigger concurrent writes alongside Manager v1 or an active rollout/config job (single-writer invariant); weaken `SAFETY INVARIANT` code; merge, tag, release, or deploy to any install (`sixtyops manager dev` or `treehouse prod sixtyops manager`). |
| **Human operator** | Pinning targets; reviewing triage and blast radius; touching hardware YubiKey to arm each rollout plan and authorize any bounded Class B resume; reviewing, merging, tagging, and deploying fixes through release gates; operating Global Stop. | N/A |

### Wrapper credential and API boundary

- **Strict MCP boundary:** The wrapper communicates with Manager only through `sixtyops-manager mcp` over the public HTTP API. It never opens SQLite, reads `SecretStore`, or contacts radio IPs.
- **Least-privilege account and scoped route split:** Manager currently ships only Viewer, Operator, and Admin roles, and mounts `crate::audit::router` and `crate::firmware::router` behind `require_admin` (`rust/src/bootstrap/mod.rs:210-213`, `rust/src/auth/web.rs:83`), so a shipped Viewer account cannot read firmware or audit endpoints yet. Slice W2 ([#1648](https://github.com/sixtyops/manager/issues/1648)) splits those read-only `GET` handlers from mutating firmware routes and introduces a dedicated non-Admin, non-Operator **scoped wrapper permission** granting read access exclusively to the permitted MCP `GET` routes below. Only the intake watcher receives a separate permission to record advisory triage notes. Slice W2 must include authorization tests verifying `200` on every required evidence readout and `403` on every forbidden write/control route. The wrapper never holds Admin or Operator roles.
- **Permitted MCP readouts (`GET` only) and W2 triage scope:** Once Slice W2 splits the read routes out of `require_admin`, the wrapper account may call only `GET /api/firmware/rollouts` (`list_firmware_rollouts`), `GET /api/firmware/rollouts/{id}?include_evidence=true` (`get_firmware_rollout`), `GET /api/firmware/live` (`get_firmware_live`), `GET /api/firmware/next-window` (`get_next_window`), `GET /api/firmware/releases` and `GET /api/firmware/overview` (`get_firmware_targets`), `GET /api/topology` (`get_topology`), `GET /api/audit` (`list_audit_events`), `GET /api/audit/verify` (`get_audit_verify`), `GET /healthz`, `GET /api/weather/status`, `GET /api/settings`, and `GET /api/config/stop` (`get_system_status`), plus Slice W2's notice readout and scoped advisory triage endpoint.
- **Forbidden write and control routes (mutating HTTP methods):** The wrapper must never call `POST /api/firmware/rollouts/{id}/resume/challenge` (target W4c), `POST /api/firmware/rollouts`, `POST /api/firmware/rollouts/auto`, `POST /api/firmware/rollouts/{id}/resume`, `POST /api/firmware/rollouts/{id}/step`, `POST /api/firmware/rollouts/{id}/cancel`, `POST /api/firmware/approve`, `POST /api/firmware/targets`, `POST /api/firmware/fetch`, `POST /api/firmware/attempts`, `POST /api/firmware/attempts/{id}/readback`, `POST /api/firmware/rollouts/{id}/members/{device_id}/readback` (target W4b), `POST /api/upload-firmware`, `POST /api/config-jobs/*` (any job create/apply/cancel), `POST /api/arming/*`, or `POST`/`DELETE /api/config/stop`.
- **Single-writer invariant:** The wrapper never triggers concurrent writes alongside Manager v1 or any active rollout or config job.

### Runtime authority vs. repository peer pickup loop

`AGENTS.md` designates the pickup loop as the sole scheduler for repository development work and prohibits loop jobs from accessing production or lab hardware. The external wrapper does **not** run inside the repository pickup loop and does not create pickup-loop wake jobs:

- The wrapper runs as an **operator-deployed product runtime** configured explicitly by the operator with the Slice W2 scoped wrapper read account (non-Admin, non-Operator) against a target Manager URL (`sixtyops manager dev` or `treehouse prod sixtyops manager`).
- When the maintenance window watcher opens a Class B code-fix PR in `sixtyops/manager`, it acts as a standard repository peer for that PR: it files or links a tracking issue, works in a Paseo worktree off `origin/main`, commits as `loop-codebot`, follows `.github/pull_request_template.md` (`## Prompt`), adds a `changelog.d/` fragment when user-facing, runs `python3 scripts/lint_manager.py` and Cargo checks, and submits to the designated independent reviewer and exact-head bench gates.

---

## Loop 1: Firmware notice intake and vetting

**Key points.** Each newly discovered firmware version triggers one advisory vetting run. Triage is strictly advisory and never modifies firmware admission or approvals.

**Detail.**

1. **Trigger:** Manager's vendor sync (`rust/src/firmware/sources/`) records newly discovered `(vendor, family, version, channel)` rows and advances a durable notice cursor exposed via `sixtyops-manager mcp` (Slice W2). The external intake watcher consumes new cursor entries and deduplicates by `(vendor, family, version)`.
2. **Release-note check:** The watcher fetches vendor release notes for that exact version and extracts:
   - Security fixes (CVEs, authentication, TLS, or management-plane fixes).
   - Performance and stability fixes (throughput, RF link stability, watchdog, reboot, or memory fixes).
   - Known issues, upgrade-path prerequisites, or model exclusions.
3. **Forum check:** The watcher searches vendor and WISP forums for field reports on that exact version and family, flagging bricking, boot loops, management lockouts, RF regressions, or pulled builds.
4. **Advisory triage packet:** The watcher records a structured summary (`ready`, `hold`, or `investigate`) with source links and key findings. `ready` is strictly advisory; Manager never treats it as an admission input or release approval.
5. **Signal notification:** When triage finishes, the watcher sends one concise Signal message with vendor, family, version, security and performance highlights, forum risk summary, Firmware Hold status, and a link to Manager to pin and preview.
6. **Fail-closed rules:**
   - Missing or unreachable release notes or forum sources record `investigate`, never `ready`.
   - The intake watcher never pins a target, never downloads images or calls `POST /api/firmware/fetch`, never clears Firmware Hold, and never creates or arms a rollout.

---

## Loop 2: Maintenance window live watcher

**Key points.** When enabled by the operator, the external watcher observes each rollout from discovery to completion or cutoff. It wakes at every window start (`start_utc_ms`), even when no rollout is armed. On startup or restart, it reads the authoritative `active_window` field from `get_next_window` (added in Slice W2) plus `list_firmware_rollouts` so it rediscovers an in-progress window even when zero rollouts are armed yet. It tracks active rollouts and replays unseen failures and terminal outcomes even after cutoff. A missing watcher never blocks Manager dispatch.

**Detail.**

1. **Periodic discovery and restart recovery.** Check active work and replay missed outcomes on startup, restart and every scan. Retry each independently on read errors.
   - **Find active work.** Read `get_next_window` and `list_firmware_rollouts` via MCP. Schedule a wake at `start_utc_ms` even for an empty window. If Manager returns `active_window` (`window_key`, `start_utc_ms`, `cutoff_utc_ms`), start polling immediately, even when the list is empty and `next_window` points to a later window. Observe every matching `queued`, `running` or `held` rollout. Deduplicate active observers by window key and rollout ID. Keep polling for new rollouts through cutoff even after an earlier rollout completes.
   - **Replay missed outcomes and reconcile expired unfinished rollouts.** Page through `list_firmware_rollouts` from the watcher's durable W4a cursor. Start at the first retained event if no checkpoint exists. Continue across windows even after cutoff, when `active_window` is null or when the active list is empty. A rollout can fail and reach `cancelled` or `complete` between polls. Also reconcile every unfinished (`queued`, `running`, or `held`) rollout returned by `list_firmware_rollouts` whose `cutoff_utc_ms <= now_utc_ms` (using Manager's `now_utc_ms`) and whose durable summary key `(window_key, rollout_id)` has not been committed yet. When the watcher is offline across cutoff while Global Stop is active, `worker.rs` returns early without recording a cutoff hold or W4a event, leaving the rollout `queued` or `running`; reconciling expired unfinished rows on restart guarantees the single idempotent cutoff summary is still delivered without misclassifying Stop as a fault.
   - **Deliver alerts and summaries.** For each changed rollout, read all W4a member evidence with `get_firmware_rollout`. Escalate each unseen Class A failure before the terminal summary. Use the same durable notification keys for live observation and replay. Key alerts by window, rollout and failure ID, and the single summary by window and rollout. Commit queued notifications and the cursor together. Retry failed deliveries. On a read error, retry from the last committed cursor.
2. **Full-run observation (including held waves) and authoritative Global Stop check:** While the rollout is `queued`, `running`, or `held`—through all outstanding member recoveries, late-recovery reconciliation, and any operator-authorized resume until completion, cancellation, or `cutoff_utc_ms`—the watcher monitors `get_system_status` (`GET /api/config/stop`), `get_firmware_live`, `get_firmware_rollout`, `get_topology`, and `list_audit_events`. A post-soak wave can enter `held` on its first failure while other in-flight wave members still complete or fail later; continuing to poll while `held` ensures a later Class A failure on another member is observed and escalated immediately on Signal. On every cycle—and before any stall or fault triage—the watcher checks authoritative Global Stop state (`global_stop.stopped`). Because `firmware_rollout_worker` returns immediately when Global Stop is active and can leave the rollout in `queued` or `running` without transitioning to `held` (`rust/src/firmware/rollout/worker.rs:191-193, 492-504`), the watcher must never wait for `held_reason='stop'` or misclassify an active Global Stop pause as a tooling stall.
3. **Observe Stop through clear or cutoff.**
   - If Stop is active, acknowledge it once per activation on Signal. Suspend stall timing and keep polling. Never classify Stop or a `held_reason='stop'` as a fault. Continue to escalate independent Class A evidence immediately.
   - If the Stop read fails or is ambiguous, report unknown status and retry. Do not infer a tooling stall.
   - When the operator clears Stop, refresh the rollout and audit evidence. Reset the stall timer and continue observation within the original cutoff. Stop revokes grants. Clearing Stop does not restore them. Report missing authorization to the operator and exclude that wait from stall triage. The watcher never clears Stop, arms, or resumes.
4. **End observation.** On completion, cancellation, or the original cutoff, check member evidence before queuing one summary. End that observer even if Stop is active. Replay still covers late results. Report pending recovery or failure separately. Manager retains responsibility for recovery.
5. **Halt triage.** Inspect W4a evidence for every member of a held wave—and keep re-checking as late member outcomes arrive while `held`—or for an unexplained pre-dispatch stall with confirmed clear Stop and valid authorization. Apply the Class A and Class B rules below; any late Class A outcome immediately overrides an initial Class B assessment and triggers Signal escalation.

---

## Failure classification and non-impacting code fixes

**Key points.** Class A failures stay halted and escalate immediately. Only verified Class B tooling faults qualify for a PR fix, and fixes touching safety guards or thresholds never resume the same window.

### Class A — Impacting, switch/router health, or uncertain failure (hard stop)

Any of the following confirmed outcomes is permanent Class A:
- Device offline or unreachable on fresh authenticated readback after recovery completes.
- Firmware version mismatch after flash/reboot, or a terminal `unverified_attempt` / failed readback outcome.
- Degraded RSSI, missing expected peer return, or CPE `eth0` link down when it was up before reboot.
- **Any switch or router health hold (pending PR [#1644](https://github.com/sixtyops/manager/pull/1644)):** `switch_baseline_unavailable`, `switch_port_link_failed`, `switch_traffic_failed`, or `switch_downstream_health_failed`. These holds must escalate immediately on Signal and are never Class B.
- Corrupted backup, failed pre-update snapshot on a degraded device, or unexplained RF/link regression.
- Missing or conflicting evidence about device writes or health on the required version once recovery is no longer in flight.

**Required action:** Preserve every confirmed Class A failure permanently in W4a halt evidence and leave the rollout `held`. Manager's own failure alert fires; the watcher sends an immediate additive Signal escalation with device identity, structured halt evidence, and recovery steps. Never resume in the same window.

### Transient in-progress recovery (resume-ineligible until resolved)

In a post-soak wave, one member can record a Class B tooling fault while another member is still executing a normal reboot recovery with a pending firmware recovery row in `firmware_attempts` (`pending_firmware_recovery!`: `state='held'` or interrupted `failed` outcome) or an active firmware site lease in `queue_site_leases`.

- **While in progress:** The wave is **resume-ineligible** (blocked by Precondition 7; challenge issuance and resume must fail closed). The watcher continues polling while `held` without misclassifying normal in-flight recovery as permanent Class A or recommending resume early.
- **Once recovery and leases clear:** If the recovering member finishes healthy (`succeeded`, or verified Class B late return), it does **not** permanently mark the wave Class A, so W4b/W4c verification can proceed for the failed member(s). If recovery fails or ends in any Class A condition above, that confirmed Class A failure is recorded permanently and blocks same-window resume for the rest of the window.

### Class B — Verified non-impacting tooling fault

A halt is Class B only when the root cause is a non-safety Manager tooling bug and fresh authenticated readback satisfies the proof requirement for its sub-case:
- **Tooling fault before any device write.** Durable evidence proves that no device write occurred, even if Manager created an attempt. Require fresh authenticated proof of health on the exact **starting version**, no pending firmware recovery or active site lease, and a passing live eligibility check.
- **Late healthy return after a confirmed firmware write** (a CPE rebooted cleanly and returned healthy after the recovery poll timed out, reconciled via Slice W4b): fresh authenticated readback proves **current healthy target state**—online, exact **target version**, healthy RSSI, peer return, and `eth0` link-up when previously up. Note that readback proves current healthy state, not zero outage duration (a late CPE return did experience a longer reboot outage).

**Safety-guard exclusion:** Any code fix that modifies `SAFETY INVARIANT` guards, admission gates, recovery timeouts, or health thresholds **never qualifies for same-window resume**. Such fixes must complete full review, bench proof, and release gates and take effect in a later maintenance window.

**Required action and full release path:**
1. Confirm Class B from fresh authenticated device readback and structured halt evidence.
2. Open a peer-compliant PR (claimed issue, Paseo worktree off `origin/main`, minimal fix + deterministic regression test, `python3 scripts/lint_manager.py`, Cargo checks, `.github/pull_request_template.md`, and `changelog.d/` fragment when user-facing).
3. Send a Signal notice to the operator with exact readback metrics/timestamps, root cause, PR link, and time remaining before `cutoff_utc_ms`.
4. **Full delivery gates (no out-of-band deploy):** Any code change reaches an install only after designated independent reviewer `APPROVED` on the exact head SHA, green CI and acceptance checks, exact-head real-device bench proof for engine/driver paths ([peer-operations-sop.md](../peer-operations-sop.md)), operator merge, GPG-signed release tag, build provenance, dev bench verification, and the Release workflow ([release-sop.md](../release-sop.md)). Because maintenance windows are 30–120 minutes, code fixes normally land for a **later window**; same-window resume applies only when a verified non-safety fix or late-recovery reconciliation clears full gates before `cutoff_utc_ms`.
5. The wrapper never merges, tags, releases, or deploys to any install (`sixtyops manager dev` or `treehouse prod sixtyops manager`).

---

## Bounded same-window resume contract

**Key points.** `POST /api/firmware/rollouts/{id}/resume` already ships (`rust/src/firmware/rollout/mod.rs:506-568`) and today accepts any held rollout except `cutoff` or pending recovery, resetting failed members to `pending`. Slice W4c narrows this endpoint **fail-closed** so Class A holds are rejected and only verified Class B holds may resume inside the original window with a fresh hardware YubiKey touch.

**Wave evidence.** In a post-soak wave, `batch/live.rs` keeps the first `held_device_id` and `held_reason` even if other devices fail later. These fields identify where the halt started. They cannot authorize a retry. W4a must persist the wave membership at selection and record each member's outcome, attempt ID (if any), reason and supporting evidence as results arrive, including after the rollout enters `held`. At scheduled rollout creation, freeze the original UTC interval `[start_utc_ms, window_end_utc_ms)` with the rollout. Bind each failure to that rollout, interval and window key. Never reconstruct the end from the ramp cutoff or current settings. Record the last confirmed dispatch phase and durable evidence of whether a device write occurred. Preserve this history through recovery, reconciliation, resume, cancellation and completion. Treat a serial step as a wave of one.

**Preconditions (all mandatory — canonical list linked from North Star and Rollout Logic):**
1. **Verified Class B hold.** Require `held` with a reason other than `cutoff` or `stop`. Match W4a evidence against every member of the halted wave and every failed or held rollout member. Require a known outcome for each member and at least one failure. Every failure must independently qualify as Class B. Any Class A failure, missing or conflicting evidence, or unresolved outcome blocks the entire resume, even after all leases clear. Always reject switch/router health holds, `unverified_attempt` and readback failures. A generic `ineligible` or `failed` reason alone proves nothing.
2. **Per-window resume cap:** At most **one** bounded same-window resume is allowed per rollout per maintenance window (`resume_count == 0` before resume). Any second hold in the same window closes the window; the rollout stays `held` until operator resolution (and failed-device verification if cancelled) before a later window can derive a new automatic plan.
3. **Inside the original window.** Require `start_utc_ms <= now_utc_ms < cutoff_utc_ms`. Never extend the cutoff. Reject resume if durable W4a history shows a failure in another scheduled rollout with the same window key or an overlapping window. Apply the failed-window rules below.
4. **Unchanged armed plan:** The rollout's `plan_digest`, frozen member list, device order, and target image hashes are unchanged.
5. **Active original hardware grant.** In the first dispatch transaction, persist the grant ID returned by `bind_dispatch_grant` on the rollout as immutable `original_grant_id`. Apply this rule to serial and wave dispatch. Before issuing a challenge and again in the confirmation transaction, verify that exact ID with `grant_is_active_by_id`. Check that the grant matches the frozen `plan_digest` and `window_key` and that `armed_grant_dispatch_bindings` binds it to this firmware rollout. Reject missing or inconsistent evidence and lookup errors. Never infer or replace the ID on re-arming. The shipped `rollout_grant_is_active` check can accept another matching grant.
6. **Global Stop clear:** Global Stop is inactive (reuses `worker.rs` and `dispatch/gate.rs`).
7. **No pending recovery or active attempt lease:** No rollout member has a pending firmware recovery row in `firmware_attempts` (`pending_firmware_recovery!`: `state='held'` or interrupted `failed` outcome), a non-terminal firmware attempt, or an active firmware site lease in `queue_site_leases`.
8. **Fresh verified healthy readback:**
   - Select the W4b check from durable write evidence for the failed member. `rust/src/firmware/dispatch.rs` links an attempt before staging. Neither the presence nor absence of an attempt ID proves whether a write occurred. Block both paths if the evidence is incomplete or conflicts.
   - **Proven unwritten, with or without an attempt ID.** After recovery and leases clear, require W4b member readback to verify online status, the exact starting version, current health and live eligibility. Bind the proof to the W4a failure and any linked attempt. Keep the member `failed` until an authorized retry.
   - **Late CPE return after a confirmed firmware write.** Require a matching attempt. W4b attempt readback must verify online status, the exact target version, healthy RSSI, peer return and `eth0` link-up when previously up. Require fresh authenticated proof in `firmware_attempt_reconciliations`. Keep the member `failed` until W4c confirms resume. Skip that device on resumed dispatch.
9. **Fresh hardware YubiKey touch for resume:** An authenticated human administrator completes a fresh FIDO2/WebAuthn hardware-key assertion bound to the Admin session and `(rollout_id, plan_digest, window_key, original_grant_id, resume_key)` on `POST /api/firmware/rollouts/{id}/resume`. Manager records actor, hardware key ID, fault class, and `resume_key` in `firmware.rollout.resumed`.
10. **Safety gates intact:** Every always-on gate (backup freshness, Weather Guard, NTP drift, topology order, halt-on-first-failure, cutoff, Global Stop) remains enforced for every remaining device (reuses existing dispatch checks).

**Intermediate release (W4b).** Both verification paths only append evidence. Recheck the held rollout and failed member under the write lock before recording proof. In the existing `resume()` transaction, reject a key-only request if the rollout has W4b proof or the lookup fails. Check before resetting any member. Disable Resume in the console for these holds. This prevents both a retry of a confirmed write and a skip to the next device.

**W4c confirmation.** Before issuing a challenge, check all conditions except the new assertion. On confirmation, verify the assertion. In one transaction, recheck eligibility for the complete wave, consume the challenge, increment the resume count, promote only verified Class B late returns to `succeeded`, return only verified unwritten Class B retries to `pending`, preserve prior successes, set the rollout to `running` and record the audit event. Never reset failed members in bulk.

If any precondition fails or release gates remain open at cutoff, keep the rollout `held`. An unresolved failure still blocks planning for later windows. After cancellation, require a newer verified success on the exact image for each failed device ([rollout logic](../rollout-logic.md)).

**Failed windows stay closed (Target W4c).** Shipped `rollout/auto.rs::has_unresolved_failure` checks only held and cancelled rollouts. The active-window index also excludes `complete`. Neither blocks a new plan after a resumed rollout succeeds.

Shipped `rollout/web.rs` checks unresolved failures for explicit scheduled creation only in bench mode. W4c must compare the server-resolved candidate with every scheduled failure in durable W4a history. Block a matching `window_key` or any interval overlap (`candidate.start < failed.end && failed.start < candidate.end`). Use full UTC windows even if the hours or time zone change. Keep this block after cancellation, reconciliation, completion and restart. Fail closed on lookup errors or missing or invalid bounds.

Show the block in `GET /api/firmware/plan-preview` for the window selected by `auto/curve.rs::window`. Automatic planning may advance to a later, non-overlapping window if no unresolved failure remains. Explicit scheduled creation resolves the schedule independently. In both `POST /api/firmware/rollouts/auto` and `POST /api/firmware/rollouts` with `scheduled=true`, repeat the check for the resolved window under the creation transaction's write lock before inserting approvals, a rollout or members. Apply it in normal and bench modes. Store the full UTC start and end with each scheduled rollout. Never substitute the ramp cutoff for the end or recompute bounds from a changed schedule. A cutoff alone does not count as a failure.

Apply the same history check to existing scheduled rollouts in normal and bench modes. Use their stored keys and bounds.

- **Dispatch.** For both the worker and Admin `/step`, recheck history under the dispatch transaction's write lock before each new serial or wave member start. Cover `queued` and `running` rollouts, including resumed rollouts. A prior selection or grant cannot authorize a start after a conflicting failure commits. Let in-flight recovery finish.
- **Resume.** Check history when reporting eligibility, under the write lock before issuing a challenge and again in the confirmation transaction before consuming the challenge or changing any state. A failure in another matching or overlapping rollout blocks all three steps, even with a valid assertion.
- **Only exception.** For the original held rollout's single bounded resume and subsequent dispatch, exempt only its own verified Class B failures covered by that resume. Persist their evidence IDs with the resume so dispatch can verify the exception after restart. Never exempt another rollout's failure or a later failure.

---

## Write boundaries, states, and fail-closed rules

`GET /api/firmware/plan-preview` computes a candidate selection. It creates no rollout or grant. For an existing matching rollout it can return the stored digest. If the selection drifts, the console requires a new review before arming.

| Boundary | Status | Actor / Role | Storage & State Transition | Audit Event | Fail-Closed Rule |
|---|---|---|---|---|---|
| Vendor release discovery | Shipped | Manager sync worker (`sources/mod.rs::discover`) | `firmware_releases` metadata row (`sha256 IS NULL` until fetched) | None (metadata discovery emits no `audit_events` row today) | Metadata mismatch rejects update; never auto-pins. |
| Vendor artifact fetch & verify | Shipped | Manager sync worker (`sources/mod.rs::record`) | `firmware_artifacts` verified blob + binds `firmware_releases.sha256` | `firmware.fetched` | Checksum, size, or metadata mismatch rejects artifact; never auto-pins. |
| Durable notice cursor | Target (W2) | Manager sync worker | `firmware_notices` monotonic cursor row on new `(vendor, family, version, channel)` | `firmware.notice.created` (Target W2) | Deduplicated by `(vendor, family, version)`; never triggers download or pin. |
| Notice ack & advisory triage | Target (W2) | Dedicated triage account (new W2 scoped non-Admin/Operator permission) | `firmware_release_triage`: `pending -> ready \| hold \| investigate` (idempotent by `(vendor, family, version, source_hash)`) | `firmware.triage.recorded` (Target W2) | Unreachable release notes or forums record `investigate`; strictly advisory (never admission or approval). |
| Target pin (`POST /api/firmware/targets`) | Shipped | Human Admin | Save the family target policy or pending version. | `firmware.target` on `firmware.target.<vendor>.<family>` | Reject unknown families, invalid cadence or a stale pin for a security override. |
| Rollout creation (`POST /api/firmware/rollouts/auto` or `POST /api/firmware/rollouts`) | Shipped | Human Admin via `rollout/auto.rs` or `rollout/web.rs` | Insert a `queued` row in `firmware_rollouts` and freeze ordered members in `firmware_rollout_devices`. Store `plan_digest` over the rollout ID, window key, schedule flag, start, cutoff, ordered devices, image hashes and versions. | `firmware.rollout.created` in the creation transaction | Reject invalid windows, unavailable or corrupt images and empty eligible sets. Roll back on insert or audit failure. See route checks below. |
| Rollout arming | Shipped | Human Admin + YubiKey | Active `armed_grants` row bound to `(plan_digest, window_key)` | `arming.grant.issued` | Missing hardware attestation, wrong `plan_digest`, or Global Stop blocks arming. |
| Rollout dispatch | Shipped | Manager worker or Admin step (`advance_rollout`) | `firmware_rollouts` moves from `queued` to `running`, then `held` or `complete`. | `firmware.worker.*` for worker events | Failed gates, device errors, Stop or cutoff prevent new starts. |
| Operator cancellation (`POST /api/firmware/rollouts/{id}/cancel`) | Shipped | Human Admin via `rollout/web.rs` | Set a `queued`, `running` or `held` rollout to `cancelled`. Repeat cancellation keeps that state. | `firmware.rollout.cancelled` after the state commit | Reject missing or completed rollouts. Stop new starts. Cancellation cannot undo a write or reopen a failed window. Read back state if audit fails. |
| Structured halt evidence | Target (W4a) | Manager rollout worker / step | Persist wave membership at selection. Write `firmware_rollout_halt_evidence` with the hold and append subsequent member outcomes atomically with each result. | `firmware.rollout.held` (Target W4a) | Missing or ambiguous evidence defaults fault classification to Class A (hard stop). |
| Late-recovery reconciliation | Target (W4b) | Human Admin via `Progress.svelte` ("Verify recovery") calling extended `POST /api/firmware/attempts/{id}/readback` with Manager-derived `attempt_id` (current route returns `409` once recovery is no longer pending; wrapper gets `403`) | Append proof to `firmware_attempt_reconciliations` for the W4a failure and matching attempt. Preserve the terminal `Failed` attempt, `failed` member and `held` rollout. | `firmware.attempt.reconciled` (Target W4b) | Preserves `record_result` (`in_flight + Succeeded`) and `head()` (`status != 'succeeded'`) invariants. Require durable proof of a firmware write and a matching attempt. Any missing check (version, RSSI, peer, `eth0`) keeps member failed and rollout held. Grant no success, resume or dispatch. Keep Firmware Hold intact. |
| Unwritten member verification | Target (W4b) | Human Admin via `Progress.svelte` ("Verify recovery") calling `POST /api/firmware/rollouts/{id}/members/{device_id}/readback` (wrapper gets `403`) | Append a `firmware_attempt_reconciliations` row for the W4a failure with the linked `attempt_id` if present, otherwise null. Record starting-version and health proof and live eligibility. Preserve the terminal attempt and keep the member `failed`. | `firmware.member.readback_verified` (Target W4b) | Require proof of no write. Reject pending recovery, a non-terminal attempt, an active site lease or any failed check. Grant no success, resume or dispatch. |
| Class B code-fix PR | Target (W5) | External window watcher (as peer) | Branch + PR + additive Signal alert | GitHub PR / CI / review record | Never weakens `SAFETY INVARIANT`, admission gates, timeouts, or thresholds for same-window resume; never merges, tags, releases, or deploys. |
| Resume challenge (`POST /api/firmware/rollouts/{id}/resume/challenge`) | Target (W4c) | Human Admin via Progress | Store a single-use WebAuthn challenge with the binding in condition 9. Expire it no later than cutoff. The rollout stays `held`. | `firmware.rollout.resume_challenged` (Target W4c) | Refuse issuance unless all checks except the new touch pass. A challenge grants no dispatch authority. |
| Bounded same-window resume | Target (W4c, narrows Shipped `/resume`) | Human Admin + fresh YubiKey touch | `firmware_rollouts`: `held -> running` (increments per-window `resume_count`; preserves successes, marks verified Class B late returns `succeeded` and retries only verified unwritten Class B members) | `firmware.rollout.resumed` (Shipped; W4c adds key ID and fault class) | Rejects any Class A or unresolved wave member, `cutoff`, `stop`, second hold in same window (`resume_count >= 1`), expired/revoked grant, changed `plan_digest`, Global Stop, pending recovery row or site lease, missing fresh YubiKey assertion, or unverified device. |

### Shipped creation checks

- **Automatic.** Verify the image files and recompute the plan under the write lock. Reject Global Stop, a weather hold, changed images or window, expired cutoff or a conflicting plan. Reuse a matching active rollout without another creation event. An unresolved scheduled failure blocks a new plan. Commit new approvals with the rollout.
- **Explicit.** Require distinct device IDs, supported roles and drivers, verified identity and TLS pins, known running versions and a unique matching approval per device. Reject snoozed devices. For scheduled requests, resolve the window on the server and enforce weather and cadence checks.

---

## Ordered vertical-slice delivery plan

Deliver in dependency order under sub-epic [#1646](https://github.com/sixtyops/manager/issues/1646). Keep engine slices under ~300 lines, wire real end-to-end behavior with zero new `dead_code` debt, and pass `python3 scripts/lint_manager.py`.

1. **Slice W1 ([#1647](https://github.com/sixtyops/manager/issues/1647)) — Architecture and contract alignment:**
   - Publish `docs/design/manager-agent-wrapper.md`.
   - Align `docs/north-star.md`, `docs/rollout-logic.md`, `docs/one-right-way.md`, and `AGENTS.md` with [#1646](https://github.com/sixtyops/manager/issues/1646) while keeping Shipped vs. Target exact.
2. **Slice W2 ([#1648](https://github.com/sixtyops/manager/issues/1648)) — Scoped wrapper read permission, durable firmware-notice feed, and advisory triage readouts in Manager + MCP:**
   - Split read-only firmware and audit `GET` routes out of `require_admin` (`rust/src/bootstrap/mod.rs:210-213`, `rust/src/auth/web.rs:83`) behind a dedicated non-Admin, non-Operator scoped wrapper permission covering every permitted MCP readout, with tests through the authenticated Manager router. Verify `200` on each listed readout and `403` on each forbidden control, including writes on shared paths. Verify that the read permission alone cannot record triage notes.
   - `list_firmware_rollouts` must return every open-window armed, queued, running, or held rollout **and** every expired unfinished (`queued`, `running`, or `held` with `cutoff_utc_ms <= now_utc_ms`) rollout with its window key, rollout ID, start and cutoff times, state, and grant status, even past the shipped recent-25 limit in `rust/src/firmware/rollout/present.rs`. Add tests listing more than 25 rollouts asserting both open-window rows and expired unfinished rows (for example, a `queued` or `running` rollout past cutoff while Global Stop is active) appear.
   - Extend `GET /api/firmware/next-window` (`get_next_window`) and `GET /api/firmware/live` (`get_firmware_live`) to return an authoritative server-computed `active_window` object (`{ window_key, start_utc_ms, cutoff_utc_ms } | null`) plus `now_utc_ms` whenever a scheduled window is currently open—even when zero rollouts are armed—while keeping `next_window` for the upcoming window. Add a test verifying `active_window` is populated for an empty in-progress window while `next_window` reports the future window.
   - Persist `firmware_notices` cursor rows when `rust/src/firmware/sources/` discovers a new release and emit `firmware.notice.created`.
   - Add scoped read/record routes and MCP tools for notices and advisory triage packets (`firmware.triage.recorded`).
   - Update `docs/mcp-setup.md` to document the scoped wrapper account and advisory triage tool boundary alongside read-only tools.
3. **Slice W3 ([#1649](https://github.com/sixtyops/manager/issues/1649)) — Optional external release intake watcher and Signal notifications:**
   - Build the external intake watcher runtime consuming `sixtyops-manager mcp`.
   - Fetch vendor release notes (security and performance focus), search vendor/WISP forums, record advisory triage packets, and send additive Signal notices.
4. **Slice W4a ([#1650](https://github.com/sixtyops/manager/issues/1650)) — Structured halt-evidence persistence and MCP readouts:**
   - Persist the wave roster and per-member evidence defined in the [resume contract](#bounded-same-window-resume-contract). Record `firmware.rollout.held` with the first hold. Expose all outcomes, including late results, on `GET /api/firmware/rollouts/{id}` and `GET /api/firmware/live`.
   - Extend the scoped `GET /api/firmware/rollouts` and `list_firmware_rollouts` with cursor pagination in commit order. Persist a monotonic sequence number, event type, window key and rollout ID in the same transaction as each halt, subsequent member result, completion or cancellation. Include late results after cancellation. Return changes regardless of current status. Cancellation audit delivery occurs after commit and cannot serve as the cursor.
5. **Slice W4b ([#1651](https://github.com/sixtyops/manager/issues/1651)) — Verified late-recovery readback reconciliation and console action:**
   - Extend `POST /api/firmware/attempts/{id}/readback` (or companion reconciliation endpoint) to append `firmware_attempt_reconciliations` (`firmware.attempt.reconciled`) without mutating terminal `Failed` attempt rows or breaking `record_result`. Keep the route Admin-only (wrapper receives `403`).
   - Keep the shipped readback for pending recovery available. Clearing recovery alone grants no retry or success. Distinguish unwritten verification from target-version reconciliation in each record. Neither clears Firmware Hold early.
   - Add an Admin-only **"Verify recovery"** action in `web/src/lib/Progress.svelte` for each failed or timed-out wave member. Manager derives the device, any linked attempt, both versions and the verification path from the held wave. Accept no manual IDs or raw API calls from the operator. Recheck the evidence on both routes and reject the wrong path.
   - For a proven unwritten member, use `POST /api/firmware/rollouts/{id}/members/{device_id}/readback` with or without an attempt ID. For a confirmed firmware write with a matching attempt, use `POST /api/firmware/attempts/{id}/readback` for late-return checks. Apply [condition 8](#bounded-same-window-resume-contract) and refresh W4c eligibility. Neither path writes to the device, creates an attempt or resumes the rollout.
   - **Console and API tests.** Cover an unwritten failure without an attempt and a linked `stage_preflight_failed` attempt. Preserve the original no-write evidence. Block retry verification while recovery is pending. After recovery and lease clearance, verify the starting version, health and eligibility via member readback. Assert that the proof retains any attempt ID, the member stays failed and no success is recorded. Reject target-version reconciliation for that linked attempt. Test a confirmed write with target-version checks. Missing or conflicting write evidence, a wrong route or failed readback must keep the member failed and the rollout held. Cover derived lookups, manual ID rejection, hidden or disabled non-Admin controls, wrapper `403` on both routes and eligibility refresh.
   - **W4b regression test without W4c.** Hold a rollout with a second device waiting. Verify a late return after a confirmed write. With recovery and leases clear, restart Manager and call the existing `POST /api/firmware/rollouts/{id}/resume` as Admin with only a fresh `resume_key`. Expect rejection. Run the worker and assert that the member stays failed, the rollout stays held and neither device gets a new attempt. Repeat with unwritten proof.
6. **Slice W4c ([#1652](https://github.com/sixtyops/manager/issues/1652)) — Fail-closed narrowing of same-window resume:**
   - Enforce all ten [resume preconditions](#bounded-same-window-resume-contract) in Manager. Return eligibility, blocking reasons, per-member proof, server time and the original cutoff to the Admin console. Deny wrapper access to the challenge and confirmation routes.
   - **Late return test.** Verify that challenge issuance leaves the member failed. Expire its proof before confirmation and assert no promotion or dispatch. With fresh proof and a new valid touch, confirm resume and verify that the next step skips the recovered device without a second write.
   - **Rust acceptance tests for failed windows.** In normal and bench modes, cancel a Class A failure and resolve the failed devices. Separately, resume a verified Class B hold and complete it before cutoff. Restart Manager while the original window is open. Add an eligible device. Check the server-resolved interval for each request.
     - With valid approvals, expect explicit scheduled creation in the failed window to return a conflict. After Class B completion, assert that preview and automatic creation advance to the next non-overlapping window. Allow planning there with all other gates clear. After cancellation, the shipped resolver keeps the failed window for the same key. Expect a blocked preview and a conflict on automatic creation when it selects that window.
     - In a separate Class A cancellation case, resolve the failed devices, change the end hour and restart. Verify that the key changes and the window still overlaps. Expect explicit creation to fail. If automatic planning advances, verify that it selects only a later, non-overlapping window. Also move the start past the original ramp cutoff but before the original end so the automatic resolver selects an overlapping window. Expect a blocked preview and a conflict on automatic creation. Expect explicit creation to reject that overlap too. Repeat after a time zone change and restart. Assert that each rejection adds no approvals, rollouts or members. Verify that a window starting at the original end passes the overlap check.
   - **Rust acceptance tests for existing rollouts.** In normal and bench modes, create and arm two scheduled rollouts on distinct sites with different keys and overlapping UTC windows before either fails. Keep all other gates clear. Use separate runs for these cases.
     - Record a Class A failure in the first rollout while the second is `queued`, then repeat with the second `running`. Include failure after worker selection but before dispatch. Run the worker and Admin `/step`. Assert no new attempts or device writes in either rollout. Allow active recovery to finish. Cancel the first rollout, resolve its failed devices and restart inside the overlap. Verify that the second still cannot start a serial or wave member.
     - Start a member in each rollout. Record a Class A failure in the first and a verified Class B fault in the second. Clear all leases and pending recoveries. Reject eligibility and challenge issuance for the second. Repeat with the first member reporting its Class A failure between challenge issuance and confirmation for the second rollout. Reject a valid assertion. Preserve both holds, member states and resume counts. Expect no resume event or dispatch.
     - Let the second rollout resume before the first reports its Class A failure. Verify that the next dispatch is blocked. Without the first rollout's failure, verify that the authorized Class B retry can start after restart.
   - **Rust acceptance tests for grant replacement.** With an eligible Class B hold, activate Global Stop, clear it and re-arm the same digest and window with a different grant ID. Expect challenge issuance to fail. Repeat with Stop, clear and re-arming between challenge issuance and confirmation. Reject confirmation even with a valid assertion. In both cases preserve the original grant ID, hold, member states and resume count. Expect no resume event or dispatch.
   - Replace the `resume_key`-only request in `web/src/lib/Progress.svelte`. Show the held plan, affected devices, Manager's decision and time remaining until cutoff. Disable Resume when eligibility is unknown or denied, proof is stale or incomplete, or time runs out.
   - On operator confirmation, generate `resume_key` automatically and request a single-use WebAuthn challenge from `POST /api/firmware/rollouts/{id}/resume/challenge` using the binding in condition 9. Prompt for a YubiKey touch with `navigator.credentials.get`. Submit the challenge ID, assertion and `resume_key` to `POST /api/firmware/rollouts/{id}/resume`. Verify the binding and expiry server-side. Refresh state on failure or cancellation. Never fall back to a key-only request.
   - **Rust acceptance test for mixed failures and transient wave recovery.** Run a two-site post-soak wave. Record a verified Class B failure first, then a terminal Class A failure on the other device. Verify that no lease or pending recovery remains. With the other gates open, assert that the second failure blocks eligibility, challenge issuance and direct resume. Keep both member states, the first hold and the resume count unchanged. Expect no resume event or dispatch. Repeat with missing second-member evidence. Also obtain a valid challenge for two verified Class B failures, invalidate the second proof before confirmation and expect the same refusal with a valid assertion. Finally, test transient recovery: record a Class B failure on member 1 while member 2 still holds an active site lease / pending recovery; assert eligibility and challenge issuance are blocked while recovery is in flight, then let member 2 finish healthy (`succeeded` with lease cleared), verify member 1 via W4b, and assert bounded Class B resume now succeeds with a fresh YubiKey touch.
   - **Console tests.** Verify disabled controls for missing proof and cutoff. Cover cancelled touches, stale challenges and cutoff during confirmation. Verify one successful resume after review and touch with complete Class B proof.
7. **Slice W5 ([#1653](https://github.com/sixtyops/manager/issues/1653)) — Optional external maintenance window watcher:**
   - Build the external product runtime that wakes at `start_utc_ms`, monitors each rollout from discovery via `sixtyops-manager mcp` using the W2 scoped wrapper account through `queued`, `running`, and `held` (including outstanding wave member recovery, reconciliation, and any authorized resume until completion, cancellation, or `cutoff_utc_ms`), escalates Class A holds on Signal, and opens peer-compliant PRs + Signal notices for verified Class B faults. Test an empty window that exits at cutoff, a watcher restart during an empty active window before the first rollout is armed (rediscovering `active_window` via `get_next_window`, polling until the first rollout is armed after `start_utc_ms`, and observing it through completion), a rollout created and armed after `start_utc_ms`, a watcher restart mid-window that rediscovers a running rollout, and a second rollout armed after the first completes. Verify zero control calls in every case.
   - **Replay test.** Between scans, arm a rollout, record a Class A failure and cancel it before the next poll. With no active rollout, expect one Signal escalation followed by one cancellation summary. Repeat with the watcher offline until after cutoff and with a failed evidence read. Replay the same page after restart and verify no duplicate notifications or control calls. Also cover completion between polls.
   - Test Stop during `queued` and `running` beyond the stall timeout. Expect one acknowledgement, continued polling and no tooling PR. Cover unreadable Stop, clear with revoked grants, independent Class A alerts, cutoff while stopped, **watcher offline across `cutoff_utc_ms` while Global Stop remains active** (rollout still `queued` or `running` past cutoff with no W4a cutoff event; on restart, reconcile the expired unfinished rollout, check member evidence, emit one idempotent cutoff summary noting active Stop with no fault/PR, and do not duplicate on a second restart), and a **late Class A result after an initial Class B hold** in a post-soak wave (expect continued polling while `held`, immediate Class A Signal escalation, and no Class B resume recommendation). Verify zero control calls.
8. **Slice W6 ([#1654](https://github.com/sixtyops/manager/issues/1654)) — Authorized dev bench validation drill:**
   - Run an end-to-end drill on `sixtyops manager dev` under [dev-hardware-validation.md](../dev-hardware-validation.md) with a named run brief and real bench hardware, confirming backup continuity for Treehouse Ops before enabling the optional wrapper against `treehouse prod sixtyops manager`.
