# AGENTS.md

SixtyOps Manager automates firmware updates for Tachyon devices.
Follow this file before work. `CLAUDE.md` is a symlink to this file. Keep one source.

## North star

All work in this repository serves the Treehouse north star ([sixtyops/treehouse-architecture#4284](https://github.com/sixtyops/treehouse-architecture/issues/4284)):

1. Treehouse runs itself safely. Systems stay current and healthy without tending. Changes happen automatically and safely within human-approved work.
2. Problems fix themselves. The system resolves faults without a person. A physical fault degrades service invisibly until someone visits later.
3. Anyone comfortable on a ladder can fix what remains. Field work needs no technical knowledge. Remote recovery finishes within minutes and teaches the system.

Judge each change by one test: does it remove a human step or a customer-visible failure? A router change needs a human-approved plan.

For architecture decisions, target 2,000 devices on one server and growth to 10,000 with worker servers. Keep CPU and memory use low (operator decision, 2026-12-08).

## Routing

Read the matching guide before you edit files in these paths:

| Path | Guide | Scope |
| --- | --- | --- |
| `updater/**`, `static/**` | [updater/AGENTS.md](updater/AGENTS.md) | Rollout rules, app UI templates, `./dev.sh` |
| `rust/**` | [rust/AGENTS.md](rust/AGENTS.md) | Rust 2.0.0 rules, `CARGO_TARGET_DIR`, Cargo checks |
| `scripts/**`, `release/**`, `changelog.d/**`, `CHANGELOG.md` | [scripts/AGENTS.md](scripts/AGENTS.md) | Changelog fragments, release scripts, `./dev.sh` |
| `website/**` | [docs/website-agent-rules.md](docs/website-agent-rules.md) | Deferred priority, UI checks, S3 deploy trigger |
| `tests/**`, `acceptance/**` | [tests/AGENTS.md](tests/AGENTS.md) | Offline `pytest`, integration boundary, invariants |

Keep `website/` and `changelog.d/` free of `AGENTS.md` files. Any `website/**` push triggers `.github/workflows/deploy-website.yml` and uploads files to S3. `scripts/collect_changelog.py` rejects any `changelog.d/*.md` file other than `README.md` and valid fragments.

## Agent rules

Follow this file. These rules match `AGENT_LOOP_REPO_RULES` in `dev-host/config/sixtyops-manager-loop.env`. They bind loop workers. Operational how-to documents do not grant approval to exceed these limits.

- Design Manager as a standalone Tachyon product. Use Manager data and the device APIs it calls. Never require an outside system.
- Branch from `main` and target `main`. Never push directly to `main`. Use one feature per branch and PR. Use a conventional-commit PR title.
- Add one `changelog.d/<issue-number>.<kind>.md` fragment for each user-facing change (`added`, `changed`, `fixed`, `removed`, or `security`). Follow [scripts/AGENTS.md](scripts/AGENTS.md).
- Keep commits focused and atomic. Use conventional commit messages.
- Run `pytest -v` before committing. All tests must pass. Exclude `tests/integration` as shown in Commands.
- Keep `main` stable because `scripts/install.sh` always pulls `main`.
- Keep scheduled firmware work on the serial queue shipped in [#715](https://github.com/sixtyops/manager/pull/715): CPEs, then APs, then switches, one device at a time, single-bank by default, with Firmware Hold active. Use `firmware_window_ramp_minutes` (30-120) for the first used windows of a new firmware family or artifact, then the normal schedule for later windows. Persist cutoff across restarts, stop new starts at cutoff, and finish active recovery. Stop the queue on the first failure and never reopen the failed window. After the operator resolves a failure, resume in a later window and check that device first. Never bypass `updater/rollout_gate.py` or weaken `tests/test_rollout_invariants.py`. Follow [updater/AGENTS.md](updater/AGENTS.md) for full rollout details.

### Host access

- Touch the authorized dev host and known lab devices only for owner-assigned work under [docs/dev-hardware-validation.md](docs/dev-hardware-validation.md). Leave production installs to the operator.
- Never print secrets or credentials. Never put them on a command line, store them in memory, or commit them.
- If an agent changes a credential, write the new value to the lab access file in that step. Never keep it only in context.
- Keep the live loop clone under `~/repos/` untouched. Do branch work in a git worktree off fetched `origin/main`. Never switch branches or move the live clone.

### Must not do

- Keep `tests/integration` out of ordinary worker runs. For an owner-assigned dev host run under [docs/dev-hardware-validation.md](docs/dev-hardware-validation.md#dev-host-run-procedure), run only the named integration tests. Target only the authorized dev host and dedicated lab devices.
- Never create, move, or push a release tag, bump the release version, or run the Release workflow. Release tags must have a GPG signature from the release key.
- Let only the epic owner merge, and only after every review, CI, sign-off, and bench gate passes. Workers never merge. Never cancel a CI run, bypass a denial, or weaken a review gate.
- Never send direct Signal messages from owner or worker sessions.

### Stop and label agent:needs-human if

- The issue needs hardware, a release, or a production change.
- Required proof needs a live system or a prohibited action. Record the missing proof. Continue independent safe work if available.

## Commands

Use Python 3.12 or newer. CI runs these commands in `.github/workflows/ci.yml`:

```bash
python3 -m venv .venv
. .venv/bin/activate
pip install -r requirements.txt
pytest -v
docker build -t firmware-updater:ci .
```

For an offline worker run, exclude `tests/integration` before `pytest -v`:

```bash
export PYTEST_ADDOPTS="--ignore=tests/integration"
pytest -v
```

Create branch work from fetched `origin/main` in a Paseo worktree without checking out the live clone:

```bash
ws=$(paseo workspace create --isolation worktree \
  --path ~/repos/sixtyops-manager --new-branch <branch> \
  --base origin/main --json | jq -r .workspaceId)
paseo run --workspace "$ws"
```

Use an assigned worktree when the task provides one.

## Owner and worker roles

Read [docs/owner-operations-sop.md](docs/owner-operations-sop.md) before owner work and update it with lasting lessons. That SOP owns the fresh-start procedure, authority history, delegation, review routing, and sign-off gates.

- Assign one long-lived feature owner to each epic under the [feature owner model](https://github.com/isolson/personal-processes/blob/master/docs/feature-owner.md). Keep the epic issue body as the owner's only memory, with current assignees, evidence, and next action.
- Run workers as followers on one sub-issue each. Hold overlapping work if ownership is unclear.
- Delegate implementation, investigation, testing, and detailed PR reviews. Obtain independent review. The owner cannot be the designated reviewer for its team's work.
- Reuse active agents for their own task. Send review fixes to a new fix worker under [Priority and delegation](docs/owner-operations-sop.md#priority-and-delegation).
- Preserve locks, budgets, cooldowns, and round limits. Queue work if capacity is full.
- Run delegated Paseo workers in `auto` permission mode with safety review on. Use the file-overlap worker schedule in [Priority and delegation](docs/owner-operations-sop.md#priority-and-delegation). Finish active fixes first.
- Prioritize system functionality under North Star and [one-right-way](docs/one-right-way.md). Defer website work (see [docs/website-agent-rules.md](docs/website-agent-rules.md)).
- Read fresh `gh` state before reporting or acting on a PR. After a denied or failed command, read back state before retrying. Never resolve another reviewer's thread.
- Require exact-head bench proof from the operator or an approved owner for engine and driver changes. A skip does not pass.
- Start worker completion messages with `DONE from <id> (<title>):`.

### Owner merge authority

The epic owner merges a PR after every review, CI, sign-off, and bench gate passes (operator decision, 2026-11-01). The repo lead held this authority until 2026-11-10. Use an explicit subject and an empty body. Read back each merge on `main`. Follow [Review, merge and development release gates](docs/owner-operations-sop.md#review-merge-and-development-release-gates). A merge does not approve a release, a production install, or a fleet rollout. Workers never merge.

#### Slices and reviews

- Turn big goals into epics. List small slices in dependency order. Give each slice one issue and one PR. Never add `agent:ready` to an epic.
- Size each engine or driver slice before work starts. Split a slice that touches over one rollout core file (listed in [updater/AGENTS.md](updater/AGENTS.md)) or plans over 300 changed engine lines.
- For each engine slice, ask a Luna worker at high reasoning to write a one-page design note. List every write boundary, every state, and each fail-closed rule. Use only Manager data and the device APIs it calls. Send one narrow hard open question to the advisor ([Models](#models)) at medium reasoning. Ask the reviewer to check the code against the note.
- Require the first review to list every finding at once and mark each `BLOCKING` or `NON-BLOCKING`. Treat wording, link, and test-name findings as `NON-BLOCKING`.
- Limit review to Done-when items and PR-introduced defects. For a pre-existing `main` gap not worsened by the PR, open a new epic slice instead of blocking.
- Assign one reviewer to each PR for every round to check earlier findings. Send fixes to a new fix worker.
- Hold the base during review. Merge `main` into a PR or rebuild it only to resolve a conflict.
- Treat bench proof as its own gate. The designated reviewer approves the code. The owner holds exact-head bench proof before the PR enters a merge batch.

## Models

- Use GPT workers only. Use Luna by default. Use Sol only after Luna fails at a named step or for a hard design question named by a reviewer.
- For each architecture decision, ask one advisor from the other provider and follow that design. A Claude owner asks Astra, and a Codex owner asks Fable. Never ask both. Fable and Astra are never workers.
- Ask the operator for major product and safety decisions and bring a recommendation. Escalate an architecture decision to the operator only when the owner strongly disagrees with the advisor design.
- Follow model routing in [Priority and delegation](docs/owner-operations-sop.md#priority-and-delegation). Verify installed provider, model, and reasoning IDs before launch. Give an architect's design to a coding worker for implementation.
- For Manager review-round caps or disputed findings, ask Astra once and record the ruling on the PR. Escalate disputes over major product or safety decisions to the operator.

## Writing and style

- Use Simplified Technical English (STE): result first, short sentences, active voice, one idea per sentence, and one term per concept. Keep technical text factual and neutral. State rules and instructions as actions.
- In design docs, start each section with **Key points**, then **Detail**. Keep UI labels, errors, and recovery instructions consistent.
- Read `~/.claude/skills/ai-copywriter/SKILL.md` when available. Run its draft and audit loop on operator replies, issues, PR text, reviews, and sign-off packets. Also run it on commit messages, docs, UI text, comments, and docstrings. Check STE after that loop.
- Do not rewrite old comments without a task need. Skip extra marketing questions when the task is clear. If a skill is missing, report the fallback and apply these rules. Verify each skill's tools. Never claim to load a missing or unread skill.
- Never use the operator's personal name in replies, code, comments, docs, commit messages, or PR text. Use "the operator" for the role. Functional account links and legal attribution can keep required identifiers.
- In operator-facing messages and GitHub text, call the installs "treehouse prod sixtyops manager" and "sixtyops manager dev" (operator decision, 2026-11-20).
- Write each issue or PR reference as a Markdown link with `#NNN` as its text.

## UI work and skills

- Search named skills in repo `.claude/skills`, then `~/.claude/skills` and `~/.codex/skills`. Read relevant instructions before use and honor explicitly named skills.
- Do not load every skill or install a skill, plugin, or dependency just to satisfy this rule. No dedicated STE skill is bundled in this repository.
- If a skill or tool is missing, report it and stop only the affected part. Use repository guidance for work that can proceed. Preserve all safety and proof gates.
- Follow [updater/AGENTS.md](updater/AGENTS.md) for app UI (`updater/templates/` and `static/`). Follow [docs/website-agent-rules.md](docs/website-agent-rules.md) for `website/**`. Follow [tests/AGENTS.md](tests/AGENTS.md) for safety and bench checks.

## Reference docs

- [Repository guide](docs/repository-guide.md): key files, strategy, and local development.
- [North Star](docs/north-star.md), [target contract](docs/one-right-way.md), [#412](https://github.com/sixtyops/manager/pull/412), and delivery order [#413](https://github.com/sixtyops/manager/issues/413).
- [Release SOP](docs/release-sop.md): operator or explicitly approved owner only.
- [Hardware SOP](docs/dev-hardware-validation.md): deployment reality, integration test coverage, and inputs (operator or explicitly approved owner only).
- [Rollout model](docs/rollout-logic.md), [rearchitecture](docs/rearchitecture.md), and [repository hardening](docs/repo-hardening.md).

Real-target lab:
Target: authorized SixtyOps dev host and dedicated Tachyon lab devices
Paths: updater/vendors/**, updater/app.py, updater/scheduler.py, updater/rollout_gate.py
Test command: operator runs scripts/bench/run-readonly-bench.sh <full-commit-sha> --mode local-poll at the exact head SHA
Evidence location: ~/.local/state/sixtyops-bench/*.summary.txt
Link: https://github.com/isolson/personal-processes/blob/main/docs/real-target-labs.md
PR line: Bench: <SHA> | <target> | <versions> | <path or scenario> | PASS | <log link>
