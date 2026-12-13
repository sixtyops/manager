---
name: manager-ui
description: Design system, operator-console standards, WCAG 2.2 AA floor, and automated verification rules for the SixtyOps Manager 2.0 web console (rust/src/ui/assets/). Use this skill whenever you add, change, or review anything an operator sees in Manager 2.0 — layout, tabs, tables, forms, cards, status pills, modals, colors, typography, YubiKey arming, mobile views, or loading/empty/error states. Replaces generic consumer frontend-design skills for Manager UI work.
---

# SixtyOps Manager 2.0 UI (Operator Console)

**BLUF:** Manager 2.0 is a dense, glance-driven, high-uptime WISP NOC operator console (PatternFly / Cloudscape / Elastic UI / Carbon / Grafana canon) — **not** a marketing site. Reuse Manager's `:root` design tokens (`UI_STYLE_GUIDE.md`), follow the 3-layer operator layout (`docs/ui-principles.md`), never leak raw developer internals (epochs, raw JSON, bare hashes), and never ship UI without passing deterministic mechanical linters and browser checks.

**Do NOT use `.claude/skills/frontend-design/SKILL.md`** for Manager 2.0 — that skill targets consumer/marketing surfaces with decorative aesthetics and explicitly conflicts with operator-console density and token rules.

## Authority & Peer References

- In-repo design tokens: [`UI_STYLE_GUIDE.md`](../../../UI_STYLE_GUIDE.md)
- In-repo layout & disclosure principles: [`docs/ui-principles.md`](../../../docs/ui-principles.md)
- Product safety & hardware arming contract: [`docs/north-star.md`](../../../docs/north-star.md)
- Peer operator-console systems (cite one when proposing any new pattern): **PatternFly** (OpenShift), **Cloudscape** (AWS Console), **Elastic UI** (Kibana), **Carbon** (IBM), **Grafana** dashboard best practices.

## Architecture & Page Structure (3 Fixed Layers)

Keep the Manager 2.0 UI zero-build, strict-CSP (`default-src 'none'; script-src 'self'; style-src 'self'`), vanilla HTML/CSS/JS embedded in `rust/src/ui/assets/`.

1. **Top bar + Compact Status Strip (always visible):**
   - Brand + signed-in identity/role + Sign out.
   - Global Stop status banner with clear visual severity and an accessible `<dialog>` confirmation modal (never browser `prompt()`).
   - Compact fleet/compliance KPI strip (`Online`, `Offline`, `Drift`, `Pending Pins`, `Active Rollout`) using `tabular-nums`.
2. **Tabbed Workspace (never a giant vertical wall of unrelated forms):**
   - **`Fleet & Devices`** — Recovery store status/setup, Sites, Add/Edit Device, live fleet table with single-line rows, TLS pin approval, and config backup action.
   - **`Firmware & Rollouts`** — Firmware upload/approval and staged rollout status/controls (CPE → AP → Switch).
   - **`Config & Drift`** — Fleet drift table with filter pills, scoped standards, structured safe config preview/approve/run.
   - **`YubiKey Arming`** — Hardware key registration (`residentKey: 'discouraged'`, `authenticatorAttachment: 'cross-platform'`, `userVerification: 'required'`), active key list with confirm-before-revoke, and WYSIWYS work arming (`allowCredentials` with `transports: ['usb', 'nfc']`, human-readable expiry).
   - **`Audit & Backups`** — Searchable/filterable audit log and encrypted backup controls.
3. **Persistent Bottom Status Bar:**
   - Shows live connection/freshness state, active rollout or Global Stop summary, and clear actionable notices without forcing the operator to scroll to the bottom of a long page.

## Mechanical Token & Contrast Contract (Enforced in CI by `scripts/lint_ui.py`)

Every color lives in `:root` in `rust/src/ui/assets/v2.css`. **Never write a raw `#hex` literal outside `:root`.**

| Family | Purpose | Rule |
|---|---|---|
| `--primary` (`#0D9488`) / `--primary-fill` (`#0F766E`) | Interactive controls, active tabs, focus rings, filled primary buttons | Never use teal for status; never use `--primary` behind white text (use `--primary-fill` for `>= 4.5:1` contrast) |
| `--info-bg` / `--info-text` | Running / scheduled / informational state | Never color interactive buttons blue |
| `--success-bg` / `--success-text` | Online, healthy, compliant, complete | Always pair with a word or icon (never color alone) |
| `--warning-bg` / `--warning-text` | Caution, pending pin, held, canary | Text on warning surfaces must meet `>= 4.5:1` |
| `--danger` / `--danger-bg` / `--danger-text` | Destructive actions, offline, drift, Global Stop | Solid fill `#B91C1C` with `#FFFFFF` text (`>= 4.5:1`) |
| `--page-bg`, `--card-bg`, `--surface-subtle`, `--text`, `--muted`, `--border`, `--control-border` | Neutrals | `--text` and `--muted` on `--card-bg` and `--page-bg` must meet `>= 4.5:1`; `--control-border` `>= 3:1` |

Typography & Density:
- Use `var(--font-sans)` (`IBM Plex Sans` / system fallback) and `var(--font-mono)` (`IBM Plex Mono` / monospace) for IPs, MACs, serials, digests.
- Apply `font-variant-numeric: tabular-nums` to all tables, KPI counters, firmware versions, and timestamps.
- One compact industrial density — do not add density or theme preference toggles.
- Mobile (`<= 768px`): zero horizontal page overflow, `>= 44px` tap target height for interactive controls, `16px` minimum input font size to prevent iOS Safari focus zoom.

## Strict Do / Don't Rules

### Do
- Render **all three non-success states** for every fetch: loading (`role="status"`), specific empty state with an immediate call to action, and inline error alert with a Retry action (never leave a failed API looking like an empty list).
- Display **inline feedback directly beside the form or action** that triggered it (never only in an off-screen bottom banner).
- Format **all timestamps in human-readable form** (`YYYY-MM-DD HH:MM UTC` or localized `Intl.DateTimeFormat`, never raw Unix epoch seconds like `1797123295`).
- Require an accessible `<dialog>` confirmation before destructive or fleet-mutating actions (`Activate Global Stop`, `Revoke key`, `Cancel rollout`, `Run config job`). State plainly when an action cannot be undone.
- Capture `const formEl = ev.currentTarget;` **synchronously before any `await`** in async event listeners.
- Use `textContent` / `document.createElement` DOM construction exclusively (zero `innerHTML`).
- **Never ask the operator for discoverable information.** The Add a radio modal exposes only IP address, login username, and login password (all required); Manager auto-discovers vendor, model, role, firmware, serial, connected CPEs, and Site from SNMP `sysLocation` after TLS pin. Reserve human input for YubiKey touch, TLS trust, and fleet policy intent. Show SNMP location mismatches in plain English (`Radio says "X" · Site expects "Y"`) with a "Fix SNMP location" action routed through Hardware YubiKey Arming.

### Don't
- **Don't** use raw `window.prompt()`, `window.alert()`, or `window.confirm()`.
- **Don't** use `innerHTML`, `outerHTML`, `insertAdjacentHTML`, or inline `style=` / `on*=` attributes.
- **Don't** expose raw JSON `<textarea>{}</textarea>` or raw `<pre>{...}</pre>` dumps as the primary operator workflow — provide structured fields/tables and tuck raw details behind an optional expandable disclosure.
- **Don't** hide critical state (Global Stop, failed rollouts, unverified pins) inside collapsed panels or hover-only tooltips.
- **Don't** add CSS frameworks (Tailwind, Bootstrap, MUI) or JS build chains.
- **Don't** add decorative animations, skeletons, or spinners — honor `prefers-reduced-motion` and keep the console motion-free.

## Deterministic Verification Contract (December 2026 Standard)

Deterministic engines — **never** an agent eyeballing its own code — own pass/fail:
1. **Static mechanical linter (`python3 scripts/lint_manager.py --base-ref origin/main`):**
   - Zero raw hex colors outside `:root` (`[ui-raw-hex]`)
   - WCAG 2.2 AA contrast ratios (`>= 4.5:1` text, `>= 3:1` borders/controls) (`[ui-contrast]`)
   - Zero `innerHTML`, zero `prompt()`/`alert()`/`confirm()`, zero `ev.currentTarget` after `await`, zero inline `style=`/`on*=` (`[ui-js-hygiene]`, `[ui-html-hygiene]`)
2. **Real headless browser gate (Playwright + `axe-core` in CI):**
   - Zero `console.error`, zero uncaught `pageerror`, zero `>= 400` HTTP responses across initial load and every tab.
   - Zero `axe-core` WCAG 2.2 AA violations at desktop (`1280×800`) and mobile (`390×844`).
   - Zero horizontal page overflow on mobile (`390px`) and all interactive controls keyboard-reachable with visible `:focus-visible`.
   - Use user-facing locators (`getByRole`, `getByLabel`, `getByText`) — never brittle CSS IDs.
   - **Never** let an agent auto-update visual regression baselines without human review.

## Pre-Merge UI Checklist

- [ ] Read `UI_STYLE_GUIDE.md`, `docs/ui-principles.md`, and this skill.
- [ ] `python3 scripts/lint_manager.py --all --base-ref origin/main` passes with zero UI violations.
- [ ] All fetches render explicit loading, empty, and inline error states (no silent failures, no 4xx on page load).
- [ ] Zero raw Unix timestamps, zero raw `prompt()`/`alert()`/`confirm()`, zero `innerHTML`.
- [ ] Keyboard pass: `Tab` reaches every interactive control in order with visible `:focus-visible`, and `Escape` closes open dialogs.
- [ ] Mobile pass (`390px` wide): zero horizontal page overflow, controls `>= 44px` tall.
- [ ] Headless Playwright + `axe-core` acceptance suite passes (0 console errors, 0 network `>= 400`, 0 WCAG AA violations).
