# MikroTik firmware acceptance plan

Manager can read the running RouterOS version on the hEX S E60iUGS.
Physical and scheduled updates remain disabled. See the [isolated CHR bench](mikrotik-update-bench.md) for the manual virtual-router path. This plan defines the evidence needed
before enabling them. It grants no authority to update a device.

## First target

Test one patch per minor series on the ARM hEX S.
The observed baseline is 7.20.8. Select the target from verified artifacts
in the Manager store once the package checks below pass. Keep RouterBOOT
unchanged for this test.

| State | Required evidence and stop conditions |
| --- | --- |
| Identify | Verify the approved SSH key, model, serial, architecture and running version. Read installed packages, free space, pending changes and RouterBOOT settings. Stop if any required value is unknown. |
| Validate | Match the main package and installed extras to the architecture and target version. Verify provenance, checksums, release policy, free space and the supported upgrade path. Reject partial package sets, downgrades and existing staged changes. |
| Authorize | Verify a recoverable configuration snapshot and local recovery access. Follow the [hardware SOP](dev-hardware-validation.md#lab-firmware-authority). Require an approved plan and window, arming, Global Stop checks, a site lease and off-box audit. Keep fleet writes bound to the hardware key. |
| Stage and reboot | Use the shared executor. Record intent before each package upload and before the reboot request. Verify staged files before reboot. If a response is lost, reconcile device state before any retry. Hold if the outcome remains uncertain. |
| Recover | Reconnect with bounded backoff. Check the original pin and serial. Require two fresh reads of the target version, package set and RouterBOOT state. Verify tagged management access and bridge membership against the baseline. Stop the queue on the first failure. |

Use the [rollout rules](rollout-logic.md) for holds, cutoff, recovery and
restart. Keep RouterOS devices out of scheduled writes until the router role
has an explicit rollout order. The lab bridge configuration does not assign
a switch slot.

## RouterOS 7 lab sequence

Follow the [four-step hEX S matrix](mikrotik-7x-bench.csv).
Start on 7.20.8 and test 7.21.5, 7.22.3, 7.23.8 and 7.24.8 in order.
These are the highest patch versions in each series in the inventory.
Keep the bench isolated. MikroTik published 7.22.3 before 7.21.5.
Review the older build for missing fixes before authorizing that step.

The 2026-12-16 inventory uses MikroTik's [stable](https://mikrotik.com/download/changelogs?channelFilter=stable)
and [long-term](https://mikrotik.com/download/changelogs?channelFilter=longTerm)
lists. The hashes describe downloaded ARM files. Verify the approved store
artifact independently before use. No row grants write authority.

1. Start from the measured 7.20.8 baseline. Verify one RouterOS package, automatic RouterBOOT upgrades off, local recovery and the tagged management path. Check for unexpected staged files and pending changes.
2. Run the [two-account check](mikrotik-lab-setup.md#compare-password-and-public-key-login) before the first upgrade and after every reboot. Require two successful sessions per method with the approved key and original serial.
3. Record elapsed recovery time, package and bootloader versions, free space, VLAN membership, login outcomes and unexpected changes. Keep vendor notes separate from reproduced defects.
4. Stop on a failed check. Preserve the evidence and confirm recovery before planning a later window. Never skip a failed step or silently switch authentication methods.

## RouterBOOT boundary

[RouterBOOT](https://help.mikrotik.com/docs/spaces/ROS/pages/40992878/RouterBOARD)
is the board bootloader. Record `current-firmware`, `upgrade-firmware` and
`auto-upgrade`. Stop the package-only test if automatic bootloader updates
are enabled or unknown. A bundled upgrade version can change while the
running bootloader stays the same. A bootloader write and its subsequent
reboot require a separate approved plan and recovery proof.

## RouterOS 6.x migration

Plan about 20 upgrades starting around 6.45.x on a separate v6 unit. Choose the exact releases
after identifying its installed patch, model, architecture and supported
upgrade path. Repeat both login methods at every step. Record the first
release where key algorithms, CLI output, package layout or VLAN recovery
change. Do not assume the v7 key type works on the older platform.

Physical model and starting patch are TBD. Keep this work independent of
the v7 bench. Use CHR to reproduce the 6.49.21 host-key mismatch and test
intermediate releases. No physical v6 release has passed.

On dedicated hardware, first complete [read-only qualification](mikrotik-lab-setup.md#physical-routeros-6x-case).
Check the exact model, package set and supported release sequence.
[MikroTik's upgrade guide](https://help.mikrotik.com/docs/spaces/ROS/pages/328142/Upgrading%20and%20installation)
describes 7.12.1 as an intermediate release for the v6 Upgrade channel.
Verify each hop independently before approving the next one. Stop on
changed trust, lost management access or a configuration mismatch.

## Evidence for enabling updates

Record the exact commit, hardware, package digests, starting and target
versions, recovery results and two read-backs. Test a lost response, a
restart during recovery and a changed SSH key in isolation first.
Keep `supports_firmware` false until the exact model passes a live upgrade.
Protocol proof does not approve a release or a fleet rollout.
