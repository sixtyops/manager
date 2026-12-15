# Manager 2.1 mockups ([#1493](https://github.com/sixtyops/manager/issues/1493))

Design: [../v2.1-sveltekit-ui.md](../v2.1-sveltekit-ui.md). Open each HTML file in a browser. `mock.css` holds the tokens from `rust/src/ui/assets/v2.css`.

| File | Screen | Scheme | Renders |
|---|---|---|---|
| `fleet.html` | Fleet, Quick setup, signal margin and raw RF columns, link detail card | light | `shots/fleet-1440.png`, `shots/fleet-375-full.png` |
| `firmware.html` | Firmware and Rollouts, window picker, arming drawer open, error toast | dark | `shots/firmware-1440-full.png`, `shots/firmware-375-full.png` |
| `arming.html` | YubiKey Arming, Global Stop on, armed window held | dark | `shots/arming-1440.png`, `shots/arming-375-full.png` |
| `compliance.html` | Config Compliance drift table and standards | dark | `shots/compliance-1440.png`, `shots/compliance-375-full.png` |

Render: `PLAYWRIGHT_NODE_MODULES=~/repos/wifi/ui/node_modules/ node ~/.claude/skills/ui-review-checks/scripts/shoot.mjs <file> shots --label <name> --sizes phone,desktop`.
Mockup-only: the bottom bar is static and the drawer is absolute so full-page captures show them in place. In the app both are sticky or fixed.

## ux-heuristics audit, 2026-12-14 (round 3, after operator feedback)

Verdict: PASS
User and task: WISP operator scans fleet RF health, sets the window, arms it, fixes drift.

Changes asked for and done: prose cut to one sub line per panel, SVG state icons with terse labels, signal margin tied to distance and band with raw RSSI, distance, and frequency beside it, link detail card with full telemetry.

Fixed before posting:
1. blocks, fleet 375: sticky table header blanked the first rows in the full-page capture. Fix: header static in the mockup.

Passed: system status, status agreement (KPIs match rows, quick setup matches key count, armed work matches Global Stop), recognition and zero manual entry, real-world terms, layout, error prevention, consistency, minimal text.
Not checked: 320 px, hover popovers, live data.

DONE: verdict PASS, 1 finding fixed

## ux-heuristics audit, 2026-12-14 (rounds 1 and 2)

Verdict: PASS after fixes (second pass 2026-12-14 found 3 more on the arming page)
User and task: WISP operator checks fleet state, sets the maintenance window, arms it with a YubiKey, and fixes config drift.

Fixed before posting:
1. misleads, fleet: Quick setup step 3 read "not done" while the fleet showed 44 radios. Status agreement. Fix: step 2 (YubiKey) is the open step and the KPI shows 0 ready keys.
2. misleads, fleet: a CPE was queued for TNA 1.15.2 while the bottom bar showed a Firmware Hold on TNA 1.15.2. Fix: hold moved to ePMP 5.11.2.
3. misleads, firmware: a canary rollout ran while a stopped rollout showed an unresolved failure and a hold blocked the same artifact. Fix: running rollout is manual; stopped rollout is resolved and re-queued; hold passed.
4. misleads, arming: two tabs were selected. Fix: one tab selected.
5. blocks, arming 375: the two panels overflowed the viewport. Layout. Fix: grid children get `min-width: 0`.
6. polish, firmware: version chips stretched full width. Fix: `align-self: flex-start`.
7. misleads, arming: the YubiKey Arming tab was selected but the page also held the Config Compliance panel. Consistency. Fix: split into `arming.html` and `compliance.html`.
8. misleads, arming: an "armed" window and "next window armed" in the bottom bar while Global Stop was on. Status agreement. Fix: pill reads "armed, held" and the row and bottom bar say it runs only after Global Stop is resumed.
9. polish, arming and compliance: half the page was empty at 1440. Fix: added the "How arming works" panel and the Standards scope table.

Passed: system status, recognition and zero manual entry (no input for model, version, checksum, window key, plan, or key ID), real-world terms, error prevention (confirm on Stop, Revoke, Disarm; error toast with Retry), consistency (one filled primary per panel), minimal text.
Not checked: 320 px with keyboard, hover popovers, live data.

DONE: verdict PASS, 9 findings fixed
