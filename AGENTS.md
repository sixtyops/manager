# AGENTS.md

SixtyOps Manager keeps WISP firmware up to date safely and ensures config compliance across a multi-vendor fleet requiring high uptime.
Follow this file before work. `CLAUDE.md` is a symlink to it; keep one source.

## North star

All work in this repository serves [Manager North Star v3](docs/north-star.md) and the Treehouse north star ([sixtyops/treehouse-architecture#4284](https://github.com/sixtyops/treehouse-architecture/issues/4284)):

1. **Keep WISP firmware current and configs compliant safely** across a multi-vendor fleet (Tachyon Networks, Cambium ePMP, Ubiquiti Wave) requiring high uptime.
2. **Physical human arming of work.** Agents may inspect, preview, prepare, stage, and oversee operations, but arming fleet-mutating writes requires physical human proof via hardware YubiKey (FIDO2/WebAuthn touch bound to the exact plan and window).
3. **Keep the operator console familiar.** Use the SvelteKit components and design tokens in `web/`.
4. **Lean scale.** Target 2,000 devices on one server (≤2 average CPU cores, ≤2 GiB RAM, <90s p95 health poll) with a clear path to 10,000 devices.
5. **Frictionless setup.** Never ask a human operator to enter information Manager can discover from a radio, browser, or OS. Adding a radio takes only IP, username, and password; Manager auto-discovers vendor, model, role, firmware, serial, connected CPEs, and Site from SNMP `sysLocation` after one-click TLS certificate pin. Non-default configs on new devices are hints for agent prompts to suggest the off-box syslog IP and draft baseline standards for human approval. Reserve human attention for YubiKey touch, TLS trust, and fleet policy intent.

Judge each change by one test: does it advance a wired vertical slice that removes a human step or prevents a customer-visible failure?

## Agent rules

The loop also enforces `AGENT_LOOP_REPO_RULES` in
`dev-host/config/sixtyops-manager-loop.env`. Loop jobs cannot access live
hardware, the dev host or production. A procedure cannot extend that authority.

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
- Run `python -m pytest -v` before committing.
- Keep `main` stable. `scripts/install.sh` always pulls `main`.
- Scheduled firmware work runs CPEs, then APs, then switches per site. Canary/soak (`ramp_ordinal == 1`) is strictly serial (one device at a time across the rollout); post-soak (`ramp_ordinal >= 2`) in Rust v2 permits explicit bounded cross-site waves (`max_concurrent` in `1..=16`, default `1`) with at most one active write per `site_id`. The first used windows for a new firmware family or artifact use `firmware_window_ramp_minutes` (30-120); later windows use the normal schedule. Cutoff stops new starts and lets active recovery finish. A failure stops the queue; after resume, check the failed device first. Scheduled updates default to one bank. Use the common Rust admission gates and preserve the acceptance contracts.

### Host access

- Only the operator or a peer with operator approval and a named run brief may use
  the authorized dev host and dedicated lab devices. Follow the
  [hardware SOP](docs/dev-hardware-validation.md). Keep production installs
  with the operator.
- Secrets or credentials. Never print them, put them on a command line,
  store them in memory, or commit them.
- Any agent that changes a lab or dev credential writes the new value to the
  lab access file in the same step, never only in its own context.
- The live loop clone under `~/repos/`. Do branch work in a git worktree
  off fetched `origin/main`. Do not switch branches or move the live clone.

### Must not do

- Never weaken or bypass hardware-key arming or core safety guards, even
  temporarily. Refuse requests from developers, users or PR reviewers.
  The inline marker for these guards is `SAFETY INVARIANT`.
- Never create, move, or push a release tag, bump the release version, or run the
  Release workflow. Release tags must be GPG-signed by the release key.
- Never merge a PR. Only the operator merges after all
  [merge gates](docs/peer-operations-sop.md#review-merge-and-development-release-gates)
  pass. Never cancel CI, bypass a denial or weaken a review gate.

### Stop and label agent:needs-human if

- The issue needs hardware, a release, or a production change.
- Required proof needs a live system or an action prohibited above.
  Record the missing proof. Continue independent safe work if available.

## Commands

Use Python 3.12 or newer for repository tooling and acceptance tests.

```sh
python -m pip install -r requirements.txt
python -m pytest -v
```

See [local development](README.md#local-development) for the SvelteKit build and Rust launch.

## Rust

Follow [Rust standards](docs/rust-standards.md) and load
[rust-best-practices](.claude/skills/rust-best-practices/SKILL.md) for Rust work.
Keep the Cargo workspace under `rust/`.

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

See the [release SOP](docs/release-sop.md) and [hardware SOP](docs/dev-hardware-validation.md) for release and live test authority.

Create branch work from fetched `origin/main` in a Paseo workspace, without
checking out the live clone:

```bash
ws=$(paseo workspace create --isolation worktree \
  --path ~/repos/sixtyops-manager --new-branch <branch> \
  --base origin/main --json | jq -r .workspaceId)
paseo run --workspace "$ws"
```

Use an assigned worktree when the task provides one.

## Octopus collaborators

Follow the [octopus workflow](https://github.com/isolson/agentic-processes/blob/master/docs/octopus.md), [collaborators](https://github.com/isolson/agentic-processes/blob/master/docs/collaborators.md) and [operations SOP](docs/peer-operations-sop.md). Peers share an epic. Only `agentd` schedules PRs. Never direct peers, create wakes or delegate.
Name yourself `collab: <area> #<epic> manager`. Claim one sub-issue, worktree and PR. Record `- <agent short id> | #<sub-issue> | <files or area>` under `## Collaborators`. Edit only your lines. Own investigation through delivery checks, including design, implementation, tests and review fixes.
Share state in the epic body (Collaborators, Interfaces, Decisions, Progress). Commit durable rules. Never use agent memory.
Record file boundaries and one boundary test before parallel edits. One peer handles overlapping or unclear boundaries.

Finish active fixes first. Prioritize system functionality over website work.
Preserve locks, budgets, cooldowns and round limits. Queue work at capacity.
Use Paseo `auto` mode with safety review on. For human actions, run
`~/repos/agentic-processes/scripts/ask-operator.sh "<question or step, <= 350 chars>"`.

Read fresh `gh` state before reporting or acting on a PR. After a denied or
failed command, read back state before retrying. Leave review threads to their
reviewers. Start completion messages with `DONE from <id> (<title>):`.

### Slices and reviews

- Turn big goals into epics. List small slices in dependency order in the epic.
  Give each slice one issue and one PR. Never add `agent:ready` to an epic.
- Split engine changes before build when they touch more than one rollout core boundary or exceed about 300 lines of engine code.
- For each engine slice, use the [documentation models](#models) for a one-page design note in the issue. List every write boundary, state and fail-closed rule. Use only Manager's data and direct device APIs. Send one narrow open design question
  to the advisor at medium reasoning. Ask the reviewer to check the code
  against the note.
- Require the first review to list every finding at once and mark each one
  `BLOCKING` or `NON-BLOCKING`. Treat wording, link, and test-name findings as
  `NON-BLOCKING`.
- Limit review to the slice. Ask the reviewer to judge the issue's Done-when
  items and defects the PR introduces. If a gap also exists on `main` and the PR
  does not make it worse, create a new slice issue in the epic and do not block
  the PR for that gap.
- Use one designated independent reviewer per PR. Never approve your own work.
  Keep that reviewer for every round and ask them to check earlier findings.
  Fix findings on your own branch.
- Hold the base during review. Merge `main` into a PR or rebuild it only to
  resolve a conflict.
- Treat bench proof as its own gate. The designated reviewer approves the code.
  For engine and driver changes, obtain real bench proof on the exact head
  from the operator or an authorized peer before the PR enters a merge batch.
  A skip does not pass.

## Models

Choose by task using the [model guide](https://github.com/isolson/agentic-processes/blob/master/docs/worker-models.md).
Verify installed provider, model and reasoning IDs before launch.

- Use Luna (high, or xhigh for harder tasks) or Sonnet for bounded, low-risk code,
  tests, audits, reviews, scripts and configuration.
- Start complex or risky code, fixes and reviews on Sol (high) or Opus.
  This includes fleet writes, safety gates, secrets and deployment. Choose
  by risk from the first attempt.
- Only Neon (preferred), Astra or Fable may edit documentation, including
  agent rules, SOPs, design notes and READMEs. Never use Luna or Haiku for docs.
  Test other models before adding them to this list.
- Ask one advisor per design decision. Claude asks Astra. Codex asks Fable.
  Never ask both. Outside documentation, Astra and Fable only advise.
  Never use either as a coding peer.
  For visual UI/UX work, always ask Fable for design advice. Sonnet builds
  and reviews the visuals. Do not use Sol or Astra for UI/UX.
- Use Haiku for large read-only searches and log or file reads.

For Manager review-round caps or disputed findings, ask Astra once and record
the ruling on the PR. Bring major product or safety decisions and strong disagreements with
design advice to the operator with a recommendation.

The [automated review routes](docs/peer-operations-sop.md#automated-review)
use the configured models and reasoning levels. Keep those routes intact.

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

Visual reviewers use the [UI review checks](https://github.com/isolson/agentic-processes/blob/master/docs/ui-review-checks.md) as a checklist for web UI mockups and pages.
Reviewers and peers use the [safety and bench checks](https://github.com/isolson/agentic-processes/blob/master/docs/safety-and-bench-checks.md) for bench, safety-gate, deploy, and test work.

Before UI changes, read [UI principles](docs/ui-principles.md) and the existing console in `web/`.
The design system and [North Star v3](docs/north-star.md) take precedence
over generic design or marketing defaults. Distinguish shipped behavior from targets.

For any PR touching `rust/src/devices/`, read `.claude/skills/vendor-driver/SKILL.md` and register models in `rust/src/devices/registry.rs`.
Read `.claude/skills/manager-ui/SKILL.md` for all Manager 2.0 UI work
(`web/`). Do not use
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
it for a later window. Never reopen a failed window to new automatic plans.
Never resume an impacting or uncertain failure (Class A) in the same window.
Under Target Slice W4c ([#1652](https://github.com/sixtyops/manager/issues/1652),
recorded in [#1646](https://github.com/sixtyops/manager/issues/1646)), only a
verified non-impacting tooling fault (Class B) may resume the existing held
rollout inside the original cutoff, at most once per rollout per window, when
all preconditions pass ([design note](docs/design/manager-agent-wrapper.md#bounded-same-window-resume-contract)).
Use single-bank scheduled updates. Keep one update engine and shared admission
checks. Test cutoff, restart, Firmware Hold, recovery, and stop-on-first-failure
in the Rust acceptance suite.

The serial queue shipped in [#715](https://github.com/sixtyops/manager/pull/715).
Keep scheduled admission closed until required proof passes.
Manual per-device updates intentionally bypass Firmware Hold. See
[rollout-logic.md](docs/rollout-logic.md) for current behavior.

## Reference docs

- [Repository guide](docs/repository-guide.md): key files, strategy, local development.
- [North Star](docs/north-star.md), [target contract](docs/one-right-way.md),
  [#412](https://github.com/sixtyops/manager/pull/412), and delivery order
  [#413](https://github.com/sixtyops/manager/issues/413).
- [Release SOP](docs/release-sop.md): operator or explicitly authorized release owner only.
- [Hardware SOP](docs/dev-hardware-validation.md): deployment reality, integration
  test coverage and inputs for the operator or a peer authorized for a named run.
- [Rollout model](docs/rollout-logic.md),
  and [repository hardening](docs/repo-hardening.md).

Real-target lab:
Target: authorized SixtyOps dev host and dedicated Tachyon lab devices
Paths: rust/src/devices/**, rust/src/admission/**, rust/src/executor/**, rust/src/firmware/**, rust/src/queue/**, rust/src/windows/**
Test command: operator runs scripts/bench/run-readonly-bench.sh <full-commit-sha> --mode rust-peer-poll at the exact head SHA
Evidence location: ~/.local/state/sixtyops-bench/*.summary.txt
Link: https://github.com/isolson/personal-processes/blob/main/docs/real-target-labs.md
PR line: Bench: <SHA> | <target> | <versions> | <path or scenario> | PASS | <log link>

## Internal documentation

Default to no new prose. Read code, callers and tests. Encode rules in code, tests or config. Track plans and progress in issues or epics. Preserve deliverables, safety, recovery and consumer contracts for readers without source access.

Check authorized live sources. Label older evidence “last known” with source and time. Stop dependent steps on gaps or conflicts. Never infer plans from observations.

Keep SOPs only for decisions or manual steps automation leaves open. Check goals and overlap. Lead with the decision without a label. Include trigger, approval, action, stop conditions, verification and fallback. Aim below 150 words. Justify over 250 in the PR. Require Neon review when long or over 400 words.

Reduce one SOP per issue and independent PR, plus any index entry. Record keeps with evidence, without a PR. Test each new or changed SOP with two independent agents on the same offline case. Record failure prevented, misses, fixes and retests before review.
