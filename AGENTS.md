# AGENTS.md

SixtyOps Manager automates firmware updates for Tachyon devices.
Follow this file first. `CLAUDE.md` symlinks here. Keep one source.

## North star

Serve the Treehouse north star ([sixtyops/treehouse-architecture#4284](https://github.com/sixtyops/treehouse-architecture/issues/4284)):

1. Treehouse runs itself safely within human-approved work.
2. Faults fix themselves invisibly before a site visit.
3. Field work needs no technical skill. Remote recovery finishes in minutes.

Test every change: does it remove a human step or customer-visible failure? Router changes need a human-approved plan.
Target 2,000 devices on one server and 10,000 with worker servers at low CPU and memory use (operator decision, 2026-12-08).

## Routing

Read the matching guide before editing these paths:

| Path | Guide |
| --- | --- |
| `updater/**`, `static/**` | [updater/AGENTS.md](updater/AGENTS.md) |
| `rust/**` | [rust/AGENTS.md](rust/AGENTS.md) |
| `scripts/**`, `release/**`, `changelog.d/**`, `CHANGELOG.md` | [scripts/AGENTS.md](scripts/AGENTS.md) |
| `website/**` | [docs/website-agent-rules.md](docs/website-agent-rules.md) |
| `tests/**`, `acceptance/**` | [tests/AGENTS.md](tests/AGENTS.md) |

Keep `website/` and `changelog.d/` free of `AGENTS.md` files.

## Agent rules

Rules match `AGENT_LOOP_REPO_RULES` in `dev-host/config/sixtyops-manager-loop.env` and bind workers. How-to docs never expand authority.

- Keep Manager standalone for Tachyon devices. Use only Manager data and device APIs.
- Branch from `main`, target `main`, never push to `main`. Use one feature per PR with conventional commits and PR titles.
- Add one `changelog.d/<issue-number>.<kind>.md` fragment per user-facing change. See [scripts/AGENTS.md](scripts/AGENTS.md).
- Run offline `pytest -v` before commit. All tests must pass. Keep `main` stable because `scripts/install.sh` pulls `main`.
- Keep scheduled firmware work on the [#715](https://github.com/sixtyops/manager/pull/715) serial queue: CPEs, then APs, then switches, one device at a time, single-bank by default, with Firmware Hold active.
- Use `firmware_window_ramp_minutes` (30-120) for first used windows of a new firmware family or artifact, then the normal schedule.
- Persist cutoff across restarts, stop new starts at cutoff, and finish active recovery.
- Stop the queue on first failure and never reopen the failed window. After the operator resolves a failure, resume in a later window and check that device first.
- Never bypass `updater/rollout_gate.py` or weaken `tests/test_rollout_invariants.py`. See [updater/AGENTS.md](updater/AGENTS.md).

### Host access

- Touch the authorized dev host and lab devices only for owner-assigned work under [docs/dev-hardware-validation.md](docs/dev-hardware-validation.md). Operator owns production installs.
- Never print, pass on CLI, store in memory, or commit secrets or credentials.
- Write any lab or dev credential change to the lab access file in the same step.
- Keep the live loop clone under `~/repos/` untouched. Use an assigned or Paseo worktree off fetched `origin/main`.

### Must not do

- Never run `tests/integration` in ordinary worker runs. Owner-assigned dev host runs under [docs/dev-hardware-validation.md](docs/dev-hardware-validation.md#dev-host-run-procedure) run only named integration tests on the authorized dev host and lab devices.
- Never create, move, or push a release tag, bump the release version, or run the Release workflow. Release tags require the GPG release key.
- Never cancel CI, bypass a denial, or weaken a review gate.
- Never send direct Signal messages from owner or worker sessions.

### Stop and label agent:needs-human if

- Work needs hardware, a release, or a production change.
- Proof needs a live system or prohibited action. Record missing proof and continue safe work.

## Commands

Use Python 3.12+. Offline worker tests:

```bash
export PYTEST_ADDOPTS="--ignore=tests/integration"
pytest -v
```

CI runs `.github/workflows/ci.yml`.

## Owner and worker roles

Read [docs/owner-operations-sop.md](docs/owner-operations-sop.md) before owner work and update it with lasting lessons.

- Assign one epic owner under the [feature owner model](https://github.com/isolson/personal-processes/blob/master/docs/feature-owner.md). Keep the epic body as the owner's only memory.
- Run workers as followers on one sub-issue each in Paseo `auto` mode with safety review on. Hold unclear overlap.
- Delegate build, investigation, testing, and detailed review. Obtain independent review. The owner cannot be the designated reviewer for its team's work.
- Follow [Priority and delegation](docs/owner-operations-sop.md#priority-and-delegation) for worker reuse, new fix workers, overlap, locks, budgets, cooldowns, and round limits. Finish fixes first.
- Prioritize system functionality under North Star and [one-right-way](docs/one-right-way.md). Defer website work ([docs/website-agent-rules.md](docs/website-agent-rules.md)).
- Read fresh `gh` state before acting or reporting, and read back state after denied or failed commands. Never resolve another reviewer's thread.
- Require exact-head bench proof from the operator or approved owner for engine and driver changes. A skip fails.
- Start worker completion messages with `DONE from <id> (<title>):`.

### Owner merge authority

The epic owner merges after all review, CI, sign-off, and bench gates pass (operator decision, 2026-11-01). Follow [Review, merge and development release gates](docs/owner-operations-sop.md#review-merge-and-development-release-gates) with an explicit subject, empty body, and `main` readback. Merge never approves a release, production install, or fleet rollout. Workers never merge.

#### Slices and reviews

- Split goals into ordered epic slices, one issue and PR each. Never add `agent:ready` to an epic.
- Split engine or driver slices touching over one rollout core file ([updater/AGENTS.md](updater/AGENTS.md)) or over 300 changed engine lines.
- For engine slices, assign a high-reasoning Luna design note (write boundaries, states, fail-closed rules, Manager data and device APIs only) plus one medium-reasoning advisor question ([Models](#models)). Review against the note.
- List all first-review findings as `BLOCKING` or `NON-BLOCKING` (wording, links, and test names are `NON-BLOCKING`).
- Review only Done-when items and PR-introduced defects. Open a new epic slice for pre-existing `main` gaps.
- Keep one reviewer across rounds and send fixes to a new fix worker. Hold the base unless resolving a conflict.
- Keep bench proof separate from code review and hold it before merge batch entry.

## Models

- Use GPT workers only: Luna by default, Sol only after Luna fails a named step or for a reviewer-named hard design question.
- Ask one cross-provider advisor per architecture decision and follow it (Claude owner asks Astra, Codex owner asks Fable). Never ask both. Fable and Astra are never workers.
- Escalate major product and safety decisions to the operator with a recommendation. Escalate architecture only on strong disagreement with the advisor.
- Verify installed IDs before launch and hand designs to coding workers ([Priority and delegation](docs/owner-operations-sop.md#priority-and-delegation)).
- Ask Astra once for review-round caps or disputed findings and record the ruling on the PR. Operator decides product or safety disputes.

## Writing and style

- Use Simplified Technical English (STE): result first, short active sentences, one idea per sentence, one term per concept, factual tone. Start design-doc sections with **Key points**, then **Detail**.
- Run `~/.claude/skills/ai-copywriter/SKILL.md` draft-and-audit on operator, GitHub, doc, UI, commit, and comment text, then check STE. Report fallback if missing. Never claim unread skills.
- Never use the operator's personal name. Use "the operator" (functional account links and legal attribution excepted).
- Call installs "treehouse prod sixtyops manager" and "sixtyops manager dev" (operator decision, 2026-11-20).
- Link every issue or PR as `[#NNN](url)`.

## UI work and skills

- Search named skills in `.claude/skills`, `~/.claude/skills`, then `~/.codex/skills`. Read before use. Never install skills or dependencies to satisfy a rule.
- Report missing skills or tools, stop only the affected part, and keep all safety and proof gates.

## Reference docs

- [Repository guide](docs/repository-guide.md), [North Star](docs/north-star.md), [target contract](docs/one-right-way.md), [#412](https://github.com/sixtyops/manager/pull/412), [#413](https://github.com/sixtyops/manager/issues/413).
- [Release SOP](docs/release-sop.md) and [Hardware SOP](docs/dev-hardware-validation.md) (operator or approved owner only).
- [Rollout model](docs/rollout-logic.md), [rearchitecture](docs/rearchitecture.md), [repository hardening](docs/repo-hardening.md).

Real-target lab:
Target: authorized SixtyOps dev host and dedicated Tachyon lab devices
Paths: updater/vendors/**, updater/app.py, updater/scheduler.py, updater/rollout_gate.py
Test command: operator runs scripts/bench/run-readonly-bench.sh <full-commit-sha> --mode local-poll at the exact head SHA
Evidence location: ~/.local/state/sixtyops-bench/*.summary.txt
Link: https://github.com/isolson/personal-processes/blob/main/docs/real-target-labs.md
PR line: Bench: <SHA> | <target> | <versions> | <path or scenario> | PASS | <log link>
