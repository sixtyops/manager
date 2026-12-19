# Operator console principles

Manager keeps firmware current and detects config drift. Operators should
be able to leave an armed plan unattended. Overview should answer three
questions at a glance.

- Is work on track?
- What will happen in the next maintenance window?
- Do I need to act?

See the [North Star](north-star.md) for product goals and
[rollout logic](rollout-logic.md) for the rules that govern scheduled work.

## Current console

The [SvelteKit console](../web/src/routes/+page.svelte) opens on Overview.
Keep the same navigation on phones and laptops. Show actions the signed-in
role can take. Keep Global Stop accessible across tabs.

| Tab | Operator task |
| --- | --- |
| Overview | Check the next window, firmware progress and config drift. |
| Fleet | Add radios, verify trust, assign sites and inspect devices. |
| Firmware | Set family targets, timing and safeguards. Review, arm and track a plan. |
| Config | Define standards, inspect drift and review fixes. |
| More | Manage accounts, keys, arming policy and backups. Check activity or sign out. |

Firmware → Timing uses an On/Off switch for scheduling. It selects the
browser time zone when no zone is saved. Offer a list for overrides or
when detection fails. Preserve the saved zone when the operator travels.

## Approved Overview design

Use these criteria to review [#1525](https://github.com/sixtyops/manager/pull/1525).
Check the installed build before describing the forecast or AM/PM labels
as available.

1. **Lead with the maintenance window.** Keep it at the top. When scheduling
   is off, offer setup there. Otherwise show the date, start, end, zone and
   cutoff. Default to 12-hour time with AM and PM.
2. **Show one useful next action.** Guide a new operator to add a radio.
   Offer plan review for eligible updates. Show armed status or link to
   progress during a rollout. When work stops, show why and how to proceed.
   If nothing needs attention, a status is enough.
3. **Keep config drift visible.** Link the affected field count to the
   differences. Distinguish unknown results from confirmed compliance.
   Keep schedule and drift data usable if the fleet refresh fails.
4. **Keep connectivity secondary.** Outside maintenance windows, show neutral
   fleet counts. During a window, flag an offline AP, router or switch when
   it needs attention. Give Global Stop, failed work and recovery priority.
   An offline CPE alone is always informational. Link to Fleet for details.

### Fleet on the desired version

Divide the number of devices on their family's desired version by **all
managed devices**. Include devices without targets in the total and show
their count. If no targets exist, say so.

Plot the current percentage as a solid point. Use a dashed, stepped line
for the forecast. Label dates and percentages. Count only eligible updates.
Each step assumes the operator approves that window and the updates succeed.
Hide the projection when scheduling is off, work is paused or no starts are
eligible. Mark unsaved pace changes as a draft.

For example, 34 of 50 devices on target gives 68% now. If 14 more can update
and two have no target, the forecast ends at 96%. Let operators expand the
graph for counts and assumptions by window. Hide empty activity charts.

## Minimize input and explanation

Use what Manager can discover from the radio, browser or operating system.
Ask for trust decisions and policy choices.

- Show each signal once. Lead with a short label, value and visual cue.
  Pair color with a word, shape or icon. Make details accessible by touch,
  mouse and keyboard. Keep failures and trust decisions visible.
- Place an On/Off switch beside the setting it controls. Use checkboxes for
  selection. Let operators review and discard changes. Save only the edits
  and their required settings.
- Ask for the radio IP, username and password. Discover device details and
  suggest the site from SNMP `sysLocation` after TLS pin approval.
  Show location mismatches. Never silently overwrite a site assignment.

## Make consent explicit

Scheduling defines when work can run. Arming authorizes a specific plan.
Offer an explicit downgrade when the target is older, including a move from
beta to an older stable release. Show versions and scope before confirmation.
Use verified release data so operators never have to retype it.

Keep arming beside the plan. Show affected devices, changes, window, cutoff
and grant expiry. Require human WebAuthn proof under the configured key policy.
A changed plan or another window needs fresh proof.

Show progress by site and device. Distinguish a hold before work starts
from a failed update. Show the failed device and the reason for the stop.
After resume, Manager checks that device first.

Keep Global Stop and held work visible. Stop blocks new writes. Cutoff stops
new starts. Both let active recovery finish. Never offer an action that
bypasses a failed gate or reopens a failed window.

## Visual guidelines

These rules shipped in Fleet and Firmware Progress in
[#1626](https://github.com/sixtyops/manager/pull/1626). Apply them to every
list of comparable records. Tokens live in `:root` of
[console.css](../web/src/routes/console.css). The shared phone grid is
`.device-grid`. Sources: Apple HIG typography and layout, Material lists,
IBM Carbon data tables, NN/g proximity, WCAG 2.2.

### Type scale

Use four levels. Rank by size, weight and color. Do not add a fifth level
to a record.

| Level | Content | Size | Weight | Color | Token |
| --- | --- | ---: | ---: | --- | --- |
| Primary | Hostname, or the role when the hostname is empty | 15px | 500 | `--ink` | `--device-title` |
| Secondary | IP link | 13px (14px on desktop) | 400 | `--iris` | `--device-meta` |
| Supporting | Model, firmware, result | 13px | 400 | `--muted` | `--device-meta` |
| Metadata | Role (AP, CPE, SWITCH) | 11px | 500, 0.04em tracking | `--muted` | — |

- Reserve bold (600 and up) for site headings, counts and critical states
  such as failed, held and Global Stop.
- IP links have no underline at rest, a trailing ↗ (12px, `aria-hidden`)
  and an underline on hover only. Keep every IP in one column. Widen the
  column to 156px (`--ip-width`) when any address carries an HTTP prefix.
- Keep inputs at 16px to prevent zoom on phones.

### Alignment grid

Use fixed keylines. Variable device content never moves a neighbor.

Phone (760px and narrower), `.device-grid`:
`28px | minmax(0, 1fr) | clamp(122px, 35vw, 174px) | 44px`, two rows of at
least 44px, line height 20px.

| Column | Token | Holds |
| --- | --- | --- |
| Leading icon, 28px | `--device-icon` | Health or vendor mark on one centerline |
| Primary, flexible | — | Line 1 hostname, line 2 model; one left edge |
| Value | `--device-value` | Line 1 IP, line 2 firmware; right-aligned, one right edge |
| Trailing, 44px | `--device-action` | Chevron centered across both lines. No other control on phones |

Desktop (761px and wider), Fleet:
`minmax(0, 1fr) 134px var(--ip-width, 134px) 160px 44px 66px 44px 44px` for
name, model, IP, firmware, signals, Trust, Snooze and chevron. Column gap 8px.

- Hostname and model share a left edge. IP and firmware share a right edge.
- Leading icons share a centerline and show connectivity only (connected,
  offline, warning, unknown). The chevron stays vertically centered.
- Roles, warnings, Trust buttons, missing values and nested CPE indents
  never shift other columns. Put a long warning on a third line that spans
  the grid.
- Right-align numbers and versions. Tabular figures are on by default.

### Edge buffers and proximity

Keep space inside a record tighter than space between records. Readers group
by proximity, so records need no extra borders.

| Measure | Value | Token |
| --- | ---: | --- |
| Inset from container wall to icon or text | 12px | `--device-inset` |
| Icon to text | 8px | — |
| Between text columns | 12px minimum | — |
| Between the two lines | 4px | `--device-gap` |
| Above line 1 and below line 2 | 20px | — |
| Divider | 1px `--line` | — |
| Record height | 88px (2 × 44px) | — |

- Inter-record separation (padding plus divider) is at least 3× the
  intra-record gap.
- Badges and alerts sit in the signals area on line 2, single line with
  ellipsis, at most 60% of the line width.

### Narrow screens (320 to 466px)

- Support 320 CSS px with no horizontal scroll. An ordinary record takes
  exactly two lines at default text size.
- Reduce in this order: drop decorative icons and repeated labels; at
  430px and narrower hide the role visually when a hostname exists (keep
  it for screen readers) and replace status words with the status icon;
  truncate hostname and model with an ellipsis; keep the complete IP and
  running version.
- Tap or keyboard-activate a record to reveal hidden fields (IP address,
  starting version, elapsed time) as label and value pairs under the row.
  Scroll an expanded record above the bottom navigation. Hover shows the
  same values through `title`. Never make hover the only path
  (WCAG 1.4.13).
- Rows carry no buttons. On phones a partial leading swipe shows the Trust
  label on an `--iris` pane and snaps back. A full swipe opens the Trust
  dialog. On desktop a click on the 13px `--iris` text action in the line 2
  value slot opens the same dialog. Provide the same action in the details
  panel for keyboard and assistive technology users (WCAG 2.5.1).
- Reserve confirmation dialogs for Trust, arming, Global Stop and
  destructive changes.
- Never approve Trust with a swipe or row click. Show the IP address,
  transport, port and full fingerprint in the dialog. Ask the operator to
  verify the fingerprint against a trusted record. After verification,
  allow one click or keyboard activation of `Trust radio` to approve the
  displayed endpoint and fingerprint.
- Show `Needs trust` until approval succeeds, then show `Trusted`. Keep the
  record on two lines. Never place a control between two text columns or
  add a glyph for the state the action resolves.
- Targets are 44 × 44px (WCAG 2.5.5). Normal text contrast is 4.5:1;
  boundaries and icons 3:1. Text at 200% keeps every function. The focus
  ring is 3px `--iris`, inset.

### Icons and secondary actions

- Sizes: leading health 20px (stroke 2.2), vendor mark 21px, model icon
  18px on desktop and 20px on phones, inline version and status icons 16px,
  chevron 16px.
- One meaning per icon on every screen: `verified` success, `warning`
  failed, `hold` held, `timing` waiting or cutoff, `lock` armed, `target`
  target version, `chev` details.
- Desktop: hide secondary row actions such as Snooze until row hover or
  focus-within. Give them a fixed 44px column so they never shift content.
- Phones: keep the trailing column for the chevron only. Show an active
  snooze as a `Snoozed` badge in the signals area on line 2. Put the Snooze
  and Resume actions in the device details panel that opens on tap.
- Popovers such as Filters are nonmodal. Anchor them under the trigger.
  Close on pointer down outside, Escape and focus leaving. Set
  `aria-expanded` on the trigger. Keep confirmations in a named modal
  `dialog` that closes on Escape or a backdrop press (`dismissOutside`)
  except while busy.

### Visual acceptance

Check at 320, 375, 430, 466, 890 and 1440px in light and dark.

- Corresponding text edges align within 1px across records.
- Ordinary records are two lines. Hidden fields open by tap and keyboard.
- The gap inside a record is visibly smaller than the gap between records.
  All rows share one inset.
- Long names, missing hostnames, warnings, Trust and nested CPEs keep the
  grid. No IP is clipped, including HTTP addresses.

The compiled browser tests in
[test_ui_browser_gate.py](../acceptance/ui/test_ui_browser_gate.py) measure
these for Fleet and Progress. Extend them for each new screen.
