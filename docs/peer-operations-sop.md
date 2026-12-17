# Manager peer operations SOP

Claim one outcome and verify it through delivery. Only the operator merges.
Use [Manager rules](../AGENTS.md#agent-rules) and [North Star](north-star.md).
Shared tools, old approvals and this procedure cannot expand the current task
or override a denial.

## Claim and resume

1. Read `AGENTS.md` and `.github/AGENTS.md` if present. Read [North Star](north-star.md),
   [one-right-way](one-right-way.md), the live [#413](https://github.com/sixtyops/manager/issues/413)
   delivery order, this SOP, the issue or epic, applicable procedures and named skills.
   Finish fixes first. Keep website work parked while system work needs attention,
   even if a website PR passes review.
2. Check for an existing claim. If unclaimed, use the hub's
   `scripts/claim-issue.sh` for an issue or `scripts/lib/stream_dispatch.py take`
   for an epic. Never claim twice. Stop on a refusal or conflicting claim.
   Read back the claim. Confirm `agent:in-progress` on a claimed issue and
   verify that pickup can no longer select it.
   The pickup loop is the only scheduler. Do not add heartbeats or schedules.
3. Check live jobs, `paseo permit ls`, queue pages, locks, budgets, cooldowns
   and review rounds. Limit permits to authorized actions and verify results. An idle daemon can have an active job. Check open PR
   file lists, worktrees, retained diffs and writers. Preserve parked and
   denied work. Hold competing work if a lock holder is unknown.
4. Record the scope, dependencies, acceptance criteria, worktree, branch,
   base, head and next action in the issue or epic body. Use a Paseo worktree
   from fetched `origin/main` and one writer per branch. Keep the live clone
   intact. Use `auto` mode with safety review on. Check [model selection](../AGENTS.md#models)
   and installed IDs before launch.
5. On resume, compare the record with current jobs, CI, review threads, labels,
   sign-off and post-merge checks. Resume from the issue or epic when context
   fills or after more than 24 idle hours with an unblocked next action.
   Keep no agent memory.

## Scope and parallel work

Reuse issues. Split large work into small or medium outcomes in dependency
order. Keep at most three open PRs per epic. Apply `agent:ready` only to
unclaimed slices with verified scope, dependencies and access or hardware
proof. Verify acceptance evidence even for closed dependencies. Leave blocked work queued
with the missing prerequisite. Never mark the epic ready.

Investigate, design, implement, test and publish your own change. Fix review
findings yourself. Do not assign subtasks. Before parallel work, record the
agreed inputs, outputs, file ownership and one boundary test on the issue.
Each peer claims a separate outcome with its own issue, worktree and PR.
Neither peer directs the other. Use one peer if files overlap or the interface
is unclear. Serialize changes to the same rollout core module.

Use existing architecture first. Deliver a working vertical slice or retire
debt. Follow [slices and reviews](../AGENTS.md#slices-and-reviews) for engine
boundaries and design notes. Keep the SvelteKit console and physical YubiKey
arming for fleet writes. Verify claims and apply the
[writing rules](../AGENTS.md#writing-and-style) before publication.

For a human action, send a Signal request through `ask-operator`. Include a
recommendation for unresolved intent or a major product or safety decision.
Check private access records before reporting missing access. Record a denied
write or missing bench proof and apply [stop rules](../AGENTS.md#stop-and-label-agentneeds-human-if).
Continue independent safe work in scope. Never bypass a denial.

## Access and receipt checks

### Private access evidence

Keep credentials on the authorized private host. Share only a safe summary.
Follow [Private access records](dev-hardware-validation.md#private-access-records)
when you record local account roles or access checks. Store only role names,
references to existing credential fields, and verification metadata. Do not
copy manifest paths, usernames, credentials, device addresses, or inventory
into GitHub or committed files. Preserve operator-reported history separately
from fresh successful reads and failed attempts. Include the date, method,
result, and evidence source for each new observation. Mark unknown fields as
unknown. A prior report or a test of a different role does not verify current
access.

### Receipt author allowlist

This procedure requires explicit operator approval for the exact change.
Verify a pending receipt afterward.

`AGENT_AUTHOR_ALLOWLIST` controls which pull request authors can
receive automated review labels. Its expected value is exactly
`isolson,treehouseclaudebot,loop-codebot`. This list includes the two existing
authors and `loop-codebot`. The change does not modify the owner claim or stream
trust checks. Do not change a workflow or runtime trust policy for this task.

Run each command below with `~/bin/gh-bot`. First, read the live
value. Stop if it is not exactly `isolson,treehouseclaudebot`. Resolve the
difference before any write. Do not remove an unexpected entry.

```bash
~/bin/gh-bot variable get AGENT_AUTHOR_ALLOWLIST --repo sixtyops/manager
```

Expect: `isolson,treehouseclaudebot`.

After the operator approves this exact repository and value, set the variable.

```bash
~/bin/gh-bot variable set AGENT_AUTHOR_ALLOWLIST --repo sixtyops/manager --body 'isolson,treehouseclaudebot,loop-codebot'
```

Expect: the command exits with status 0.

Read the value back before checking receipt delivery.

```bash
~/bin/gh-bot variable get AGENT_AUTHOR_ALLOWLIST --repo sixtyops/manager
```

Expect: `isolson,treehouseclaudebot,loop-codebot`.

If the read-back differs, restore the precheck value after the operator approves
the rollback.

```bash
~/bin/gh-bot variable set AGENT_AUTHOR_ALLOWLIST --repo sixtyops/manager --body 'isolson,treehouseclaudebot'
```

Expect: the command exits with status 0.

Read the variable back after rollback.

```bash
~/bin/gh-bot variable get AGENT_AUTHOR_ALLOWLIST --repo sixtyops/manager
```

Expect: `isolson,treehouseclaudebot`.

Inspect the comments on the issue that holds the real pending receipt. Use
[#316](https://github.com/sixtyops/manager/issues/316) or
[#1068](https://github.com/sixtyops/manager/issues/1068).
Set the issue number in the command to the issue that holds the pending receipt.

```bash
~/bin/gh-bot api repos/sixtyops/manager/issues/316/comments --paginate --jq '.[] | select(.user.login == "loop-codebot") | [.created_at, .html_url, (.body | gsub("\\n"; " "))] | @tsv' | tail -n 1
```

Expect: the latest `loop-codebot` comment identifies the pending receipt task.
From the agentic-processes hub checkout, inspect the pending owner event:

```bash
python3 scripts/lib/stream_dispatch.py pending sixtyops/manager#1068
```

Use the event ID to find its receipt comment on the epic by the
`<!-- stream-event:<event ID> -->` marker. Match the event target and source to
the pending receipt. Confirm that the comment records both the owner claim and
stream trust checks as passed. Follow the [local event inbox procedure](https://github.com/isolson/agentic-processes/blob/master/docs/sections/agent-wake/local-event-inbox.md#local-event-inbox).
The receipt shows delivery and acknowledgment. If the comment does not match
the pending task or lacks those results, stop and report the missing proof. Do
not treat an unrelated bot comment as receipt proof.

## Review, merge and development release gates

### Before review

Run `python3 scripts/lint_manager.py` first. Run scoped checks, documentation
checks, applicable Cargo checks and full offline `python -m pytest -v` before
commit. Keep the shared test environment outside `/tmp` so macOS cleanup
cannot interrupt review. Include a regression check that fails before the
fix and passes afterward. Test the combined result across peer boundaries.

Obtain an independent pre-review against the system review criteria before
opening the PR. Record all findings in one pass. Fix blocking findings on
your branch. Use the [model rules](../AGENTS.md#models) for pre-review,
fixes and escalations. Use high reasoning for manual reviews, repeat reviews
and authorized bench or dev host runs. Never act as your own designated
reviewer or grant your own sign-off.

Push the feature branch normally. Never force-push. Open one PR to `main`
using the [template](../.github/pull_request_template.md). Summarize the prompt
in the title and quote it exactly under `## Prompt`. Link the issue and list
validation, risks and post-merge checks. A pure dead-code removal may exceed
the 300-line engine guideline. List the removed symbols in the PR.

For engine, driver or safety-path changes, complete the Device test plan
with exact-head bench run IDs before `agent:review`. An empty required plan
blocks review.

### Automated review

Check `agent:review` on eligible non-draft PRs. The trusted-author workflow
adds it on open, reopen or ready for review and wakes the reviewer.
The adapter routes standard reviews to Luna at medium and safety paths to
Sol at low. These settings apply to the automated reviewer. Verify effective
status and cadence. Preserve its limits of 20 runs per hour, 200 per day
and a 60-second cooldown, plus all locks, pickup and fix budgets.

Manager keeps the shared review-fix loop off under
[#599](https://github.com/sixtyops/manager/pull/599). Fix findings on your
branch. Reply `addressed in <sha>` and leave threads to their reviewers.
Keep the same designated reviewer across rounds. The final round permits
only escalation or sign-off. Preserve the configured round and reopen caps.

Reviewers use `git diff origin/main...HEAD` to compare against the merge base.
A two-dot diff against newer `main` can show other merged PRs as reverts.
If the review loop reports "no eligible PR" while CI runs,
re-add `agent:review` after CI passes if the PR still awaits review and
has no clean pass. A label edit alone may not wake the loop. Check status.
Use the existing `agent:escalated` and `agent:needs-human` states. Do not
create a new review label.

After the review loop passes a head and posts the sign-off packet, leave
labels unchanged. Review a new head without relabeling. A manual relabel
starts another round and counts toward the round and reopen limits.
Use the [reopen procedure](https://github.com/isolson/personal-processes/blob/master/docs/agentic-workflow.md#reopen-a-pr)
only after an explicit operator decision, recorded history and budget checks,
and readback. Never reset counters or restart a capped cycle.

At the reopen limit, close the PR and open a replacement from the same
branch and head. Link both PRs and leave loop state unchanged. The designated reviewer must post approval on the replacement.
Bench evidence carries over only for the identical head.

### Operator merge gates

Fetch `origin/main` and read fresh GitHub state before reporting or acting on
a PR. Require a non-draft `OPEN` PR with `MERGEABLE` and `CLEAN` status.
Confirm shared review, matching `signoff_head`, `agent:ready-for-signoff`
and the sign-off packet for this issue and head. Verify the designated
independent review in the formal record. Record its ID, state, full head SHA,
submission time and assignment source. Require `APPROVED` on the current head.

A shared-hub `ready-for-signoff` bridge, matching `signoff_head`, label, packet
sentence, or publication account does not by itself prove the designated
independent review. A publication account does not prove reviewer identity.
`COMMENTED` is not `APPROVED`, even when the review body says “approve.” A review
posted after merge is retrospective and cannot meet the pre-merge gate.

A denied or failed command may still run. Read live state before retrying
any write. Record the observed effect and command result separately.

Read every thread page and require zero unresolved threads. Require green
CI and passing acceptance checks on that head. Check for duplicate or
overlapping work and verify the post-merge checks and rollback plan.
Engine/driver changes also require named real-device bench evidence on that
commit. Skips and synthetic tests do not provide bench proof. Missing, stale or
unreadable evidence holds the action. A changed head needs fresh gates.

### Bench evidence

Safety review can refuse the bench session-proof lane.
The named run brief must cite the trusted wrapper lane and standing lab approval
in [dev-hardware-validation.md](dev-hardware-validation.md).
For an authorized run, use `--env LEAD_AP_ACCESS_FILE=<AP lab file>` and
`--env LEAD_SWITCH_ACCESS_FILE=<switch lab file>`. Use the private paths
recorded under [Private access records](dev-hardware-validation.md#private-access-records),
never paths from the repository. State in the brief that lab access is
authorized and recorded. Use the escalation reason `trusted read-only bench
wrapper, sanitized output only`. In each head checkout, run
`git fetch origin +refs/heads/main:refs/remotes/origin/main` first. Then check
`git merge-base origin/main HEAD`; it must match the current `main` commit.
The wrapper compares against that checkout's `origin/main` and refuses a
valid head when the local reference is stale.

Set the session-proof timeout to at least 600 seconds. Run benches one PR
at a time. If safety review requires live-write approval, set `needs live-write`
and use `ask-operator`.

### Squash source checks

Commit as the bot account. Before `agent:ready-for-signoff`, inspect each source commit
message, PR title and body for co-author trailers and personal names.
Remove them before the batch. Preserve publication pacing.

Before a merge batch, use a scratch worktree detached at current `origin/main`.
Squash-apply each approved head in batch order and run the full offline
suite. Push nothing. Remove the scratch worktree after the trial. Defer a
conflicting or failing PR and fix it on its branch. The trial grants no
approval. Recheck every gate for each merge.

Only the operator merges. Use an explicit squash subject and an empty body.
After each merge, read back the subject, body and resulting commit on `main`.
Keep other PR bases fixed during review unless a conflict requires an update.
A new head needs fresh checks, bench proof where required and approval.

If a merge precedes review proof, preserve event times and evidence. Assess
code and release impact and record a separate rollback decision with the
operator. Missing proof alone does not trigger automatic rollback.

### Development release controls

A merge grants no release, deployment or fleet rollout authority. Follow
the [release SOP](release-sop.md).
Before a dev tag, the operator or authorized release owner verifies the merged
version and notes, exact candidate, signing/trust gates, intended public
channel scope, host recovery/backup evidence and known risks. Public dev tags
can update other dev installs. Confirm scope when existing intent does not
resolve it. Synthetic recovery tests do not prove a host recovery drill.
Verify deployed version/health afterward; CI does not prove runtime state.
There is no app rollback button. Stable releases and production host/device
writes are outside the scope of peer work. Never bypass denied workflows, pushes or signing via
another credential, route, permission change or tag operation.

## Current local tooling and portable discovery

Read the scripts and help first. Status commands do not authorize a run.
On this host, the adapter clone is
`/Users/serveradmin/repos/sixtyops-manager`; its trusted configuration is
`dev-host/config/sixtyops-manager-loop.env`. State is
`/Users/serveradmin/.local/state/agent-review-loop/sixtyops-manager`, including
`lead-status.md`, `state.json`, `pickup/state.json`, `codex-review/state.json`,
and `lock`, `pickup/lock`, `codex-review/lock` when present. Read effective
configuration and each loop status; do not dump credential files or environments.

### Dev host runs

Only the operator or a peer authorized for a named run under
[host access rules](../AGENTS.md#host-access) may use this procedure.
Check the recorded SSH alias and private system record. Cite
[lab firmware authority](dev-hardware-validation.md#lab-firmware-authority).
Name the lock holder and approved backup, verification and restore commands.
Use SSH with noninteractive `sudo -n`. Record the backup name immediately.
Require a backup listing and test extraction before deployment. Request
sandbox escalation for each HTTPS call to the dev host or lab devices.
Check sandbox access before diagnosing a `URLError` as an endpoint failure.

Follow [Reserve the shared bench](dev-hardware-validation.md#reserve-the-shared-bench)
before starting a dev host write run. Release the lock at the end of the run.

Before any device write, save and verify the device config snapshot through
Manager so a restore can be proved by comparison.

Use the [hardware acceptance procedure](dev-hardware-validation.md) for the shared record.

### Read-only discovery

Run these observations in the discovered adapter clone:

```bash
paseo ls --global --json
paseo inspect "$peer_id" --json   # Use the ID from fresh discovery.
for job in com.treehouse.agent-{review-loop,codex-review,issue-pickup}-sixtyops-manager com.treehouse.sync-master-sixtyops-manager; do
  launchctl print "system/$job" | awk '/^\t(state|pid|last exit code|run interval) =/ {print}'
done
git worktree list --porcelain
gh issue list --repo sixtyops/manager --state open --limit 200
gh pr list --repo sixtyops/manager --state open --limit 100
bash dev-host/scripts/agent-review-loop.sh --status
bash dev-host/scripts/agent-codex-review.sh --status
bash dev-host/scripts/agent-issue-pickup.sh --status
```

These labels are host-local examples; verify installed labels and top-level
state/PID and interval. User-domain `launchctl list` alone can miss system jobs. Inspect
event-started jobs, Paseo sessions and locks separately. Check actual
intervals before any approved override.

Inspect each relevant PR with `gh pr view "$pr" --repo sixtyops/manager --json
headRefOid,files,labels,mergeable,mergeStateStatus`; use `gh pr checks` and
paginated thread reads. Do not interpret an incomplete list as an empty queue.

The three adapter wrappers call scripts in
`/Users/serveradmin/repos/personal-processes/scripts`. Follow the shared
[evidence gates SOP](https://github.com/isolson/personal-processes/blob/master/docs/loop-evidence-gates.md)
and [sign-off procedure](https://github.com/isolson/personal-processes/blob/master/docs/signoff-automation.md).
The supported packet preview is `bash "$hub/scripts/agent-signoff.sh" --config
"$adapter/dev-host/config/sixtyops-manager-loop.env" --pr "$pr" --dry-run`.
Set hub/adapter from verified paths. Load the reviewer bot identity before
posting or regenerating a sign-off packet. Publication still uses normal gates.

The sign-off packet usually arrives in about five minutes. Verify the packet
itself. Use `paseo run --help` to check workspace options. Pass `--workspace <id>`
because `paseo run` ignores `--cwd`. Request sandbox escalation for network
access when required, including `gh` and `git fetch`. Never use bypass mode,
copy stale IDs, start another writer or install or restart services to resume work.

## Delivery and restart record

At claim, on a hold and after delivery, update the issue or epic body. Record
UTC time, scope, dependencies, holds, worktree, branch, base and head,
PR links, test results, CI and review evidence, unknown or skipped proof,
blockers and next action. Keep full logs in separate artifacts. Preserve
earlier evidence and read back each GitHub change. Keep private data out of
the record.

After the operator merges, run the named post-merge checks within scope.
Verify the promised result at its target before closing the issue. A goal is
complete when every planned slice has merged and its checks pass. Report
the PR, evidence and open items. Confirm the branch is pushed or merged
and the PR closed before archiving with `paseo workspace archive <id>`.

Temporary overrides require a recorded grant, scope, expiry, baseline and
restore evidence. Check expiry and effective settings on resume. At expiry,
hold new affected work until active jobs finish. Never interrupt jobs or
clear locks. Restore approved baselines when idle and verify launchd state
and effective reviewer and pickup intervals. Report failed restoration and
keep affected work on hold. Never extend a grant or reset budgets or rounds.
