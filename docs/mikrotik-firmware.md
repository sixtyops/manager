# MikroTik firmware acceptance plan

Manager can read the running RouterOS version on the hEX S E60iUGS.
Firmware writes remain disabled. This plan defines the evidence needed
before enabling them. It grants no authority to update a device.

## First target

Start with one RouterOS 7 long-term package update on the ARM hEX S.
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

## RouterBOOT boundary

[RouterBOOT](https://help.mikrotik.com/docs/spaces/ROS/pages/40992878/RouterBOARD)
is the board bootloader. Record `current-firmware`, `upgrade-firmware` and
`auto-upgrade`. Stop the package-only test if automatic bootloader updates
are enabled or unknown. A bundled upgrade version can change while the
running bootloader stays the same. A bootloader write and its subsequent
reboot require a separate approved plan and recovery proof.

## RouterOS 6.x migration

Physical model and starting patch are TBD. Keep this work independent of
the v7 bench. Use CHR to reproduce the 6.49.21 host-key mismatch and test
intermediate releases. The 6.45.x family is a candidate starting point.
No physical v6 release has passed.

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
