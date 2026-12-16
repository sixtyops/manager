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
