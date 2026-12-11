# Updater and app UI agent rules

Follow [AGENTS.md](../AGENTS.md) first. Apply these rules to `updater/**` and `static/**`.

## Rollout invariants

- Use one ordered serial queue of devices that need the selected firmware (shipped in [#715](https://github.com/sixtyops/manager/pull/715)). Run CPEs before APs, then switches, one device write and recovery sequence at a time.
- Keep Firmware Hold active. Limit the first used maintenance windows for each new firmware family or artifact with `firmware_window_ramp_minutes` (30-120). Use the normal schedule for later windows.
- Persist the cutoff across restarts. Stop starting devices at cutoff and finish active recovery. Continue remaining work in the next window.
- Add new and returning devices to the derived queue.
- Persist the first failure and stop the whole queue until the operator resolves it for a later window. After resume, check the failed device first. Never reopen the failed window.
- Use single-bank scheduled updates. Keep one update engine and shared admission checks. Never bypass `updater/rollout_gate.py`.
- Keep scheduled admission closed until required proof passes.
- Keep manual per-device updates bypassing Firmware Hold by design. See [gradual-rollout.md](../docs/gradual-rollout.md) and [rollout-logic.md](../docs/rollout-logic.md).
- Test cutoff, restart, Firmware Hold, recovery, and stop-on-first-failure in [test_rollout_invariants.py](../tests/test_rollout_invariants.py).

## Engine slices and bench gates

- Follow [Slices and reviews](../AGENTS.md#slices-and-reviews) before engine or driver edits.
- Split a slice that touches more than one rollout core file (`updater/app.py` job runner, `updater/scheduler.py`, `updater/rollout_gate.py`, or `updater/database.py`) or plans over 300 changed engine lines.
- Changes to `updater/vendors/**`, `updater/app.py`, `updater/scheduler.py`, or `updater/rollout_gate.py` require exact-head bench proof from the operator or an approved owner.
- Use [safety and bench checks](https://github.com/isolson/agentic-processes/blob/master/docs/safety-and-bench-checks.md) for bench, safety-gate, deploy, and test work.

## App UI (`updater/templates/` and `static/`)

- Before UI changes, read [UI_STYLE_GUIDE.md](../UI_STYLE_GUIDE.md), [ui-principles.md](../docs/ui-principles.md), and the existing flow.
- Reuse existing tokens, components, and operator terms. Keep "Keep my fleet current" as the primary task.
- Prioritize the design system and [one-right-way.md](../docs/one-right-way.md) over generic design or marketing defaults. Distinguish shipped behavior from targets.
- Read [.claude/skills/frontend-design/SKILL.md](../.claude/skills/frontend-design/SKILL.md) for UI work in `static/` and `updater/templates/`. Follow skill discovery rules in [UI work and skills](../AGENTS.md#ui-work-and-skills).
- Use available accessibility or usability skills when useful. Check keyboard access, visible focus, clear labels, color-independent status, responsive layout, and reduced motion.
- Fable reviewers use [UI review checks](https://github.com/isolson/agentic-processes/blob/master/docs/ui-review-checks.md) for web UI mockups and pages.

## Local UI and API dev

- Run `./dev.sh` for local UI and API work without hardware. It creates the schema, runs `scripts/seed_dev_data.py`, and starts the real poller.
- Expect connection errors and backoff because seeded devices use RFC 5737 documentation addresses. The seed script does not mark setup complete.
