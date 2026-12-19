---
name: manager-ui
description: Use when you design, implement or review the SixtyOps Manager SvelteKit console, including mobile layouts, operator actions, arming and browser tests.
---

# Manager console checklist

Read the [UI principles](../../../docs/ui-principles.md) for operator priorities
and the [North Star](../../../docs/north-star.md) for product goals. Check the
current implementation before describing a feature as available. Use this
skill instead of the consumer frontend-design skill. Keep the existing
build chain and shared CSS.

## Start with the existing console

- Rust serves the [SvelteKit app](../../../web/src/routes/+page.svelte) at
  `/`. Keep `/next` as a redirect and preserve local `/setup` and `/login`.
- Keep Overview, Fleet, Firmware, Config and More in the bottom navigation.
  Keep identity and Global Stop in the header. Put key management and sign
  out under More. Respect role permissions in the UI and on the server.
- Reuse [components](../../../web/src/lib/) such as `Row`, `Icon`, `Load`,
  `Live` and `Confirm`. Use `api.js` for requests. Use `Settings.svelte` and
  `timezones.js` for schedule controls. Check saved, detected and unavailable
  time zones. Test noon, midnight and windows that cross midnight.
- Use escaped Svelte expressions and event callbacks. Never use
  `{@html}`, `innerHTML`, `outerHTML`, `insertAdjacentHTML`, string handlers
  or inline styles. Capture `event.currentTarget` before
  awaiting a request. Keep secrets out of logs, screenshots and errors.
- Show readable dates and structured fields. Reserve raw data for optional
  inspection. Show fingerprints when an operator must verify trust.

## Make each state usable

- Announce loading with `role="status"`. Explain empty results and give a
  useful next step. Show read errors beside the affected control with Retry.
  Keep unrelated panels usable. Preserve edits during background refresh.
- Reuse the [console styles](../../../web/src/routes/console.css). Keep color
  literals in `:root`. Use the existing action, status and danger tokens.
  Pair color with text or a symbol. Check contrast of at least 4.5:1 for
  normal text and 3:1 for control boundaries and meaningful graphics.
- Give controls visible labels, 44 px touch targets and visible keyboard
  focus. Use at least 16 px text in inputs. Check reduced motion, scrolling
  and focus near fixed navigation. Expose chart values without hover.
- Confirm destructive actions in a named dialog. State the scope and
  effect. Never use browser `prompt()`, `alert()` or `confirm()` dialogs.
  Test Escape, focus return and cancellation. Prevent duplicate submission.
  Show the server result before claiming success.

## Protect operator approval

Follow [rollout logic](../../../docs/rollout-logic.md). Reuse `Window`, `Plan`,
`Arm` and `Stop`. If Global Stop state is unknown, block affected writes.
Keep scheduling, review and arming separate. Bind proof to the server plan
digest and window. Show grant expiry. Never retry an uncertain write until
you read back its state.

Use [arming.js](../../../web/src/lib/arming.js) for WebAuthn. Require user
verification in both modes. Follow the registration challenge.

| Require hardware key | Authenticator attachment | Attestation |
| --- | --- | --- |
| On or missing | `cross-platform` | `direct` |
| Off | Omit the field | `none` |

Show Hardware key or Passkey from server data. When an active key exists,
require existing-key proof for enrollment and for turning off the hardware
requirement. Confirm revocation and verify the existing key proof. Test
rejected and expired challenges.

## Verify UI changes

Follow the [browser workflow](../../../.github/workflows/ui-browser-gate.yml)
for dependencies. Run these commands from the repository root in the Python
environment. Use the pinned Rust toolchain and the shared target directory.

```sh
version=$(cd rust && rustc -V | cut -d ' ' -f 2)
host=$(cd rust && rustc -vV | sed -n 's/^host: //p')
export CARGO_TARGET_DIR="$HOME/.cache/manager/cargo-target/$version-$host"
python3 scripts/lint_manager.py
python -m pytest -v
npm --prefix web ci --ignore-scripts
npm --prefix web run check
npm --prefix web test
npm --prefix web run build
python3 scripts/lint_manager.py --all --base-ref origin/main
(cd rust && cargo build --locked --bin sixtyops-manager)
ACCEPTANCE_TARGET=rust ACCEPTANCE_RUST_UI=1 \
  ACCEPTANCE_START_COMMAND="$CARGO_TARGET_DIR/debug/sixtyops-manager" \
  python -m pytest -v acceptance/ui/test_ui_browser_gate.py
```

Extend the [compiled browser tests](../../../acceptance/ui/test_ui_browser_gate.py)
with role and name selectors. Check Playwright and axe at 1440×900, 1280×800,
890×626 and 466×678. Check keyboard and touch paths, horizontal overflow,
console errors and failed requests. Require human review for visual baseline
changes. Preserve the [UI lint rules](../../../scripts/lint_ui.py) and WCAG
2.2 AA checks.
