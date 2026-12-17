# Vendor Protocol Sheet: MikroTik RouterOS

## Summary

- **Registry vendor key:** `mikrotik`
- **Family:** `routeros`
Manager polls CHR and the hEX S (E60iUGS) as routers. A bridge configuration
does not change the inventory role. Use pinned SSH on port 22. The hEX S
reader rejects REST. The CHR REST path remains pending removal in
[#1509](https://github.com/sixtyops/manager/pull/1509).

| Platform | Identity required | Evidence |
| --- | --- | --- |
| CHR | Board name `CHR` or `CHR ` with a hypervisor suffix, plus license `system-id` | Virtual lab and loopback. Store the ID with the `chr:` prefix. |
| hEX S (2025) | Board name `hEX S`, architecture `arm`, `routerboard=yes`, model `E60iUGS`, and serial number | Two matching physical SSH reads on RouterOS 7.20.8 long-term. |
| Other hardware, including RB760iGS | Require separate model registration and evidence | Unsupported. Physical RouterOS 6.x testing is pending. |

See the [lab procedure](../mikrotik-lab-setup.md) and
[access evidence](../dev-hardware-validation.md#latest-recorded-lab-access-evidence).

## Discovery and Authentication

- **SSH host-key quirks:** Zero-credential host-key capture via `read_contract::ssh::capture` on port 22. Changing the router IP keeps `Transport::Ssh` and `verified_serial`, clears approval, and requires fresh host-key approval at the new IP.
- **Role isolation:** Only `Role::Router` with no `parent_device_id` may poll MikroTik. AP peer discovery (`Role::Cpe`) stops before login with `ReadError::IdentityMismatch`.
- **Auth mechanism:** SSH password authentication over pinned host key (`read_contract::ssh::connect`).
- **Return contract:** Canonical `Result<ReadOutcome, ReadError>`.

## Identity and Role Parsing

- **SSH read commands (`ssh::READ_COMMANDS`):**
  - `/system resource print` (`platform: MikroTik`, `board-name`, `architecture-name` on hEX S, `version`)
  - `/system license print` (`system-id`, used for `CHR`)
  - `/system routerboard print` (`routerboard`, `model`, `serial-number` on hEX S)
  - `/interface ethernet print terse without-paging`
  - `/ip neighbor print terse without-paging`
- Match the board and architecture to a registry candidate. Verify the hardware model before accepting the serial. Reject duplicate required fields and changes to the verified serial.
- **Serial / hardware identity:** `system-id` for `CHR`; `serial-number` for hardware RouterBOARDs.
- **Role detection:** Router-only (`Role::Router`). Excluded from radio backup alerts and drift reports.

## Connected Peers

- **Source:** `/ip neighbor print terse without-paging` mapped to `Identity.peers` (informational; routers never trigger CPE onboarding and stay out of `polling/cpe_onboarding.rs::KNOWN_VENDORS`).

## Config Export, Secrets, and SNMP `sysLocation`

- **Status:** Disabled (`supports_backup: false`, `supports_snmp_location: false`). Excluded from `snapshots/backup.rs` and `snapshots/scrub.rs` via capability opt-out in `lint_vendors.py`.

## Firmware Rollout (Stage 3)

Manager records the RouterOS version from the resource output. It does not
track RouterBOOT separately in inventory. Physical updates and scheduled writes remain disabled.
The [manual CHR bench](../mikrotik-update-bench.md) supports one ARM64 package
on an isolated virtual router. The [first-add bench](../mikrotik-lab-setup.md)
streams the hEX S configuration over SSH before enrollment. See the [firmware acceptance plan](../mikrotik-firmware.md)
for the work required before enabling updates.

## Known hardware limits

The hEX S name alone cannot distinguish the ARM model from older hardware.
The RouterOS 6.49.21 CHR lab presented different SSH fingerprints during
repeated checks. The cause is unknown. Keep that case separate from physical
v6 testing. See [the lab results](https://github.com/sixtyops/manager/pull/1389#issuecomment-7681767807).
