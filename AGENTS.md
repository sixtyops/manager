# AGENTS.md

SixtyOps Manager keeps WISP firmware up to date safely and ensures config compliance across a multi-vendor fleet requiring high uptime.
Follow this file before work. `CLAUDE.md` is a symlink to it; keep one source.

## North star

All work in this repository serves [Manager North Star v3](docs/north-star.md) and the Treehouse north star ([sixtyops/treehouse-architecture#4284](https://github.com/sixtyops/treehouse-architecture/issues/4284)):

1. **Keep WISP firmware current and configs compliant safely** across a multi-vendor fleet (Tachyon Networks, Cambium ePMP, Ubiquiti Wave) requiring high uptime.
2. **Physical human arming of work.** Agents may inspect, preview, prepare, stage, and oversee operations, but arming fleet-mutating writes requires physical human proof via hardware YubiKey (FIDO2/WebAuthn touch bound to the exact plan and window).
3. **Stay close to the v1 UI.** Reuse the proven Python v1 layout (`updater/templates/monitor.html` and [UI_STYLE_GUIDE.md](UI_STYLE_GUIDE.md)) for Manager 2.0 rather than inventing a speculative greenfield UI.
4. **Lean scale.** Target 2,000 devices on one server (≤2 average CPU cores, ≤2 GiB RAM, <90s p95 health poll) with a clear path to 10,000 devices.
5. **Frictionless setup.** Never ask a human operator to enter information Manager can discover from a radio, browser, or OS. Adding a radio takes only IP, username, and password; Manager auto-discovers vendor, model, role, firmware, serial, connected CPEs, and Site from SNMP `sysLocation` after one-click TLS certificate pin. Non-default configs on new devices are hints for agent prompts to suggest the off-box syslog IP and draft baseline standards for human approval. Reserve human attention for YubiKey touch, TLS trust, and fleet policy intent.

Judge each change by one test: does it advance a wired vertical slice that removes a human step or prevents a customer-visible failure?

## Agent rules

Follow this file. These rules match `AGENT_LOOP_REPO_RULES` in
`dev-host/config/sixtyops-manager-loop.env`. They bind loop workers.
Operational how-to documents do not grant approval to exceed these limits.

- Design Manager as a standalone multi-vendor product (Tachyon, Cambium ePMP, Ubiquiti Wave first). Use Manager's data and direct device APIs; never require an outside system (OpenBao, NetBox, Oxidized, Signal stay optional).
- **Build thin vertical slices—no long tails.** Do not add new `#[allow(dead_code)]` / `#[expect(dead_code)]` production modules, orphaned files under `rust/src/`, `#[cfg(test)]`-gated production vendor drivers, or empty `&[]` proof/evidence tables without a wired production caller. Every PR must either wire real end-to-end capability or retire baseline debt.
- **Separate protocol proof from release approval.** Bench proof verifies a vendor/family update or apply mechanic; runtime operator approval plus YubiKey arming, hold, ramp, and halt-on-first-failure govern individual firmware releases.
- **PR subject and description = the prompt.** Every PR title (subject) must summarize the prompt given to the agent, and the PR description must start with `## Prompt` containing the exact prompt given to the agent to generate the solution. Follow [.github/pull_request_template.md](.github/pull_request_template.md).
- **Run the opinionated linter first.** Run `python3 scripts/lint_manager.py` on every change before pushing or requesting review. Deterministic lint catches architecture drift, dead-code accumulation, and prompt-contract violations faster and more reliably than agentic code review.

- Branch from `main` and target `main`. Never push directly to `main`.
  Use one feature per branch and PR.
- Add one `changelog.d/<issue-number>.<kind>.md` fragment for each user-facing
  change. Use `added`, `changed`, `fixed`, `removed`, or `security` as the kind.
  Keep commits focused and atomic. Use conventional commit messages.
- Run `pytest -v` before committing. All tests must pass. Exclude
  `tests/integration` as shown in Commands.
- Keep `main` stable. `scripts/install.sh` always pulls `main`.
- Scheduled firmware work runs CPEs, then APs, then switches per site. Canary/soak (`ramp_ordinal == 1`) is strictly serial (one device at a time across the rollout); post-soak (`ramp_ordinal >= 2`) in Rust v2 permits explicit bounded cross-site waves (`max_concurrent` in `1..=16`, default `1`) with at most one active write per `site_id`. The first used windows for a new firmware family or artifact use `firmware_window_ramp_minutes` (30-120); later windows use the normal schedule. Cutoff stops new starts and lets active recovery finish. A failure stops the queue; after resume, check the failed device first. Scheduled updates default to one bank. Never bypass `updater/rollout_gate.py` or weaken `tests/test_rollout_invariants.py`.

### Host access

- Start [new device family work](docs/dev-hardware-validation.md#new-device-families-on-sixtyops-manager-dev)
  with the shared handoff and Manager's last poll. Stop after a rejected login.
- Touch the authorized dev host and known lab devices only for owner-assigned
  work, under [docs/dev-hardware-validation.md](docs/dev-hardware-validation.md).
  Production installs stay with the operator.
- Secrets or credentials. Never print them, put them on a command line,
  store them in memory, or commit them.
- Any agent that changes a lab or dev credential writes the new value to the
  lab access file in the same step, never only in its own context.
- The live loop clone under `~/repos/`. Do branch work in a git worktree
  off fetched `origin/main`. Do not switch branches or move the live clone.

### Must not do

- Keep integration tests in `tests/integration` out of ordinary agent runs.
  An owner on a named dev host run under
  [docs/dev-hardware-validation.md](docs/dev-hardware-validation.md#dev-host-run-procedure)
  may run only the integration tests named in that run brief, against the
  authorized dev host and dedicated lab devices.
- Create, move, or push a release tag, bump the release version, or run the
  Release workflow. Release tags must be GPG-signed by the release key.
- Only the epic owner merges, and only after every review, CI, sign-off, and bench
  gate passes. Other agents do not merge. Do not cancel a CI run, bypass a
  denial, or weaken a review gate.

### Stop and label agent:needs-human if

- The issue needs hardware, a release, or a production change.
- Required proof needs a live system or an action prohibited above.
  Record the missing proof. Continue independent safe work if available.

## Commands

Use Python 3.12 or newer. CI uses these commands in `.github/workflows/ci.yml`:

```bash
python3 -m venv .venv
. .venv/bin/activate
pip install -r requirements.txt
pytest -v
docker build -t firmware-updater:ci .
```

For an offline run, exclude the integration directory before `pytest -v`:

```bash
export PYTEST_ADDOPTS="--ignore=tests/integration"
pytest -v
```

## Rust 2.0.0

Follow [Rust standards](docs/rust-standards.md) and load
[rust-best-practices](.claude/skills/rust-best-practices/SKILL.md) for Rust work.
Keep all Rust code and its Cargo workspace in `rust/` alongside Python on
`main`. Before 2.0.0, keep Rust changes out of `scripts/install.sh`, the root
`Dockerfile`, and the default service. Remove the Python implementation in
one PR at the 2.0.0 cutover.

On shared hosts, agents and local Rust builds use one Cargo target per toolchain and host. Before any Cargo command, run `export CARGO_TARGET_DIR=$HOME/.cache/manager/cargo-target/<toolchain>-<host triple>` (for example, `1.100.1-aarch64-apple-darwin`).
Never build in `<worktree>/rust/target`; each copy uses many GiB and filled the build host disk on 2026-12-10. Cargo's target-dir lock serializes parallel builds. Wait for the lock; do not work around it.
CI is unchanged.

Keep module boundaries narrow. Add abstractions only for a current need.
Use typed `thiserror` errors at boundaries. Read back uncertain device writes
before retry. Use cancel-safe selects and supervise tasks through shutdown.
Deny unsafe code unless design review approves a local exception with a
`SAFETY:` comment.

Once the workspace exists, run the opinionated linter and Cargo checks from the repo root and `rust/`. CI must pass `python3 scripts/lint_manager.py`, rustfmt `--check`, Clippy `-D warnings` with pedantic and panic/todo bans, `cargo deny`, `cargo test`, and the repository's `acceptance/` suite. Use the commands in the Rust standards.

## Release workflow

Use changelog fragments for user-facing changes. At release time, run
`python scripts/collect_changelog.py <version> <date>` to move all fragments
into the version section of `CHANGELOG.md` and remove the fragment files.
Run `python scripts/collect_changelog.py --check` to validate fragment names.

## Release notes

- Add one or two STE lines to `changelog.d/<issue-number>.<kind>.md` for each
  user-facing change. Do not edit `CHANGELOG.md` in a pull request.
- Group release fragments by kind when collecting them into the versioned
  `CHANGELOG.md` section.

The Release workflow uses `pytest -v --timeout=60`. There is no lint job in CI.
Live test commands are in the hardware SOP for the operator or an approved owner.
Run `./dev.sh` for local UI/API development without hardware. It creates the schema, runs `scripts/seed_dev_data.py`, then starts the real poller. Seeded devices use RFC 5737 documentation addresses; connection errors and backoff are expected. The seed script does not mark setup complete.

Create branch work from fetched `origin/main` in a Paseo workspace, without
checking out the live clone:

```bash
ws=$(paseo workspace create --isolation worktree \
  --path ~/repos/sixtyops-manager --new-branch <branch> \
  --base origin/main --json | jq -r .workspaceId)
paseo run --workspace "$ws"
```

Use an assigned worktree when the task provides one.

## Owner and peer roles

Read [the owner operations SOP](docs/owner-operations-sop.md) before owner work.
It owns the fresh-start procedure, authority history, review routing, and sign-off gates.

Each epic has one long-lived feature owner under the
[octopus model](https://github.com/isolson/agentic-processes/blob/master/docs/octopus.md).
The owner does the work itself: design, code, tests, PR, review fixes, and delivery.
No coordinator, Brain, or sub-worker. The epic body is its only state; do not use agent memory.
A second peer joins only for a distinct outcome behind an agreed interface (inputs, outputs, file ownership, and one boundary test on the issue), with its own issue, worktree, and PR. Neither peer directs the other. If files overlap or ownership is unclear, one peer does the work.
Obtain independent review; the owner cannot be the designated reviewer for its own work.
Preserve locks, budgets, cooldowns, and round limits. If capacity is full, queue work.
Run Paseo agents in `auto` permission mode with safety review on.
Finish active fixes first. For human-triggered actions, send a Signal message.
Prioritize system functionality under North Star and one-right-way; defer website work.
Keep the epic body, task assignees, evidence, and the next action current.

Read fresh `gh` state before reporting or acting on a PR. After a denied or
failed command, read back state before retrying; the command may have changed it.
Do not resolve another reviewer's thread. Engine and driver changes need bench
proof on the exact head from the operator or an approved owner; a skip does not pass.
Start completion messages with `DONE from <id> (<title>):`.

### Owner merge authority

The epic owner merges a PR after every review, CI, sign-off, and bench gate passes
(operator decision, 2026-11-01; the repo lead held it until 2026-11-10).
Use an explicit subject and an empty body. A merge does not approve a release, a production install, or a fleet rollout. Read back each merge on `main`. Follow
[the owner operations SOP](docs/owner-operations-sop.md#review-merge-and-development-release-gates).
Other agents never merge.

#### Slices and reviews

- Turn big goals into epics. List small slices in dependency order in the epic.
  Give each slice one issue and one PR. Never add `agent:ready` to an epic.
- Size each engine or driver slice before work starts. Split a slice before
  build if it touches more than one rollout core file: `updater/app.py` job
  runner, `updater/scheduler.py`, `updater/rollout_gate.py`, or
  `updater/database.py`. Also split a slice that plans more than about 300
  changed lines of engine code.
- For each engine slice, write a terse one-page design note (Neon preferred, or Astra/Fable; never Luna) listing every write boundary, state, and fail-closed rule. Use only Manager's data and direct device APIs. Send one narrow hard open question to the advisor (see Models) at medium reasoning. Ask the reviewer to check the code against the note.
- Require the first review to list every finding at once and mark each one
  `BLOCKING` or `NON-BLOCKING`. Treat wording, link, and test-name findings as
  `NON-BLOCKING`.
- Limit review to the slice. Ask the reviewer to judge the issue's Done-when
  items and defects the PR introduces. If a gap also exists on `main` and the PR
  does not make it worse, create a new slice issue in the epic and do not block
  the PR for that gap.
- Assign one reviewer to each PR. Keep that reviewer for every review round and
  ask them to check their earlier findings. The owner fixes findings on its own branch.
- Hold the base during review. Merge `main` into a PR or rebuild it only to
  resolve a conflict.
- Treat bench proof as its own gate. The designated reviewer approves the code.
  The owner holds exact-head bench proof before the PR enters a merge batch.

## Models

- **Documentation updates** (`AGENTS.md`, `CLAUDE.md`, `docs/**`, SOPs, design notes, READMEs): **Neon** (preferred), **Astra**, or **Fable** only. Lower models (**Luna**, **Haiku**) must never update documentation; test other models before allowing them on docs.
- **Code:** Luna is the default for bounded code slices; use Sol or Opus for complex code, risky paths, or after Luna fails a named step.
- **Advisor:** one per architecture decision from the other provider: a Claude owner asks Astra; a Codex owner asks Fable. Never ask both. Fable and Astra are never coding peers.
- Ask the operator for major product and safety decisions with a recommendation, or when strongly disagreeing with the advisor design.
- Verify installed provider, model, and reasoning IDs before launch.

For Manager review-round caps or disputed findings, ask Astra once and record the
ruling on the PR. The operator decides disputes that involve major product or
safety decisions.

## Writing and style

Keep all text terse: GitHub posts, issue and PR descriptions, review comments, docs, and code comments. Code is what matters; cut filler, recaps, and narration so agents avoid bloated context.

Use Simplified Technical English (STE): result first, short sentences, active
voice, one idea per sentence, and one term per concept. Keep technical text
factual and neutral. Keep UI labels, errors, and recovery instructions consistent.
State rules and instructions as actions to take.

Read `~/.claude/skills/ai-copywriter/SKILL.md` when available. Run its draft
and audit loop for every operator reply and new issue or PR text, review, sign-off
packet, commit message, documentation, UI text, code comment, and docstring.
Then check STE. Do not rewrite old comments without a task need. Marketing
defaults do not require extra questions when the task is clear. If the skill is
missing, report the fallback and apply these rules. Verify each skill's tools.
Do not claim to load a missing or unread skill.

Do not use the operator's personal name in replies, code, comments, docs, commit
messages, or PR text. Use "the operator" for the role. Functional account links
and legal attribution may retain required identifiers.
In operator-facing messages and GitHub text, call the installs "treehouse prod
sixtyops manager" and "sixtyops manager dev" (Isaac, 2026-11-20).
Write each issue or PR reference as a Markdown link with `#NNN` as its text.

## UI work and skills

Fable reviewers use the [UI review checks](https://github.com/isolson/agentic-processes/blob/master/docs/ui-review-checks.md) as a checklist for web UI mockups and pages.
Reviewers and owners use the [safety and bench checks](https://github.com/isolson/agentic-processes/blob/master/docs/safety-and-bench-checks.md) for bench, safety-gate, deploy, and test work.

Before UI changes, read [UI_STYLE_GUIDE.md](UI_STYLE_GUIDE.md),
[UI principles](docs/ui-principles.md), and the existing v1 flow (`updater/templates/monitor.html`). Stay close to the v1 UI layout, tokens,
components, and operator terms for Manager 2.0 rather than redesigning from scratch. Keep firmware updates, config compliance, and hardware YubiKey arming clear and direct.
The design system and [North Star v3](docs/north-star.md) take precedence
over generic design or marketing defaults. Distinguish shipped behavior from targets.

For any PR touching `rust/src/devices/`, read `.claude/skills/vendor-driver/SKILL.md` and register models in `rust/src/devices/registry.rs`.
Read `.claude/skills/manager-ui/SKILL.md` for all Manager 2.0 UI work
(`rust/src/ui/assets/`, `static/`, and `updater/templates/`). Do not use
`.claude/skills/frontend-design/SKILL.md` for the Manager operator console —
it targets consumer/marketing surfaces and conflicts with operator-console
density, token, and accessibility rules enforced by `scripts/lint_ui.py`.
Search named skills in repo `.claude/skills`, then `~/.claude/skills` and
`~/.codex/skills`. Read relevant instructions before use.
Honor explicitly named skills. Do not load every skill or install a skill,
plugin, or dependency just to satisfy this rule. No dedicated STE skill is bundled.
Use available accessibility or usability skills when useful. Check keyboard
access, visible focus, clear labels, color-independent status, responsive layout,
and reduced motion. Report missing skills or tools. Stop only the affected part;
use repo guidance for work that can proceed. Preserve all safety and proof gates.

## Rollout gotchas

The fleet rollout runs CPEs before APs, then switches per site. Keep
canary/soak (`ramp_ordinal == 1`) strictly serial (one device write and
recovery sequence at a time across the rollout); post-soak (`ramp_ordinal >= 2`)
in Rust v2 permits explicit bounded cross-site waves (`max_concurrent` in
`1..=16`, default `1`) with at most one active write per `site_id`. Keep
Firmware Hold. Limit the first used
maintenance windows for each new firmware family or artifact with the configured
minute ramp; later windows use the normal schedule. Persist the cutoff across
restarts. Stop starting devices at cutoff and finish active recovery. Continue
remaining work next window. New and returning devices join the derived queue.
Persist the first failure and stop the whole queue until the operator resolves
it for a later window. Never reopen the failed window. Use single-bank scheduled
updates. Keep one update engine and shared admission checks. Test cutoff,
restart, Firmware Hold, recovery, and stop-on-first-failure in
`tests/test_rollout_invariants.py`.

The serial queue shipped in [#715](https://github.com/sixtyops/manager/pull/715).
Keep scheduled admission closed until required proof passes.
Manual per-device updates intentionally bypass Firmware Hold. See
[gradual-rollout.md](docs/gradual-rollout.md) for current behavior.

## Reference docs

- [Repository guide](docs/repository-guide.md): key files, strategy, local development.
- [North Star](docs/north-star.md), [target contract](docs/one-right-way.md),
  [#412](https://github.com/sixtyops/manager/pull/412), and delivery order
  [#413](https://github.com/sixtyops/manager/issues/413).
- [Release SOP](docs/release-sop.md): operator or explicitly approved owner only.
- [Hardware SOP](docs/dev-hardware-validation.md): deployment reality, integration
  test coverage and inputs; operator or explicitly approved owner only.
- [Rollout model](docs/rollout-logic.md), [rearchitecture](docs/rearchitecture.md),
  and [repository hardening](docs/repo-hardening.md).

Real-target lab:
Target: authorized SixtyOps dev host and dedicated Tachyon lab devices
Paths: updater/vendors/**, updater/app.py, updater/scheduler.py, updater/rollout_gate.py
Test command: operator runs scripts/bench/run-readonly-bench.sh <full-commit-sha> --mode local-poll at the exact head SHA
Evidence location: ~/.local/state/sixtyops-bench/*.summary.txt
Link: https://github.com/isolson/personal-processes/blob/main/docs/real-target-labs.md
PR line: Bench: <SHA> | <target> | <versions> | <path or scenario> | PASS | <log link>
