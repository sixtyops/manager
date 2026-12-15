# Vendor Protocol Sheet: MikroTik RouterOS

## Summary

- **Registry vendor key:** `mikrotik`
- **Family:** `routeros`
- **Supported roles:** Router (`CHR`)
- **Transport:** Pinned SSH (22). HTTPS REST support on `main` is being removed in draft `#1509` so RouterOS is SSH-only.
- **Shipped stages:** Stage 1a poll-only (`supports_backup: false`, `supports_snmp_location: false`), Stage 2 (held), Stage 3 (held)

## Discovery and Authentication

- **SSH host-key quirks:** Zero-credential host-key capture via `read_contract::ssh::capture` on port 22. Changing the router IP keeps `Transport::Ssh` and `verified_serial`, clears approval, and requires fresh host-key approval at the new IP.
- **Role isolation:** Only `Role::Router` with no `parent_device_id` may poll MikroTik. AP peer discovery (`Role::Cpe`) stops before login with `ReadError::IdentityMismatch`.
- **Auth mechanism:** SSH password authentication over pinned host key (`read_contract::ssh::connect`).
- **Return contract:** Canonical `Result<ReadOutcome, ReadError>`.

## Identity and Role Parsing

- **SSH read commands (`ssh::READ_COMMANDS`):**
  - `/system resource print` (`platform: MikroTik`, `board-name`, `version`)
  - `/system license print` (`system-id`, used for `CHR`)
  - `/system routerboard print` (`serial-number`, used for hardware boards)
  - `/interface ethernet print terse without-paging`
  - `/ip neighbor print terse without-paging`
- **Model / SKU resolution:** `board-name` verified against `SUPPORTED_MODELS`.
- **Serial / hardware identity:** `system-id` for `CHR`; `serial-number` for hardware RouterBOARDs.
- **Role detection:** Router-only (`Role::Router`). Excluded from radio backup alerts and drift reports (`#1503`).

## Connected Peers

- **Source:** `/ip neighbor print terse without-paging` mapped to `Identity.peers` (informational; routers never trigger CPE onboarding and stay out of `polling/cpe_onboarding.rs::KNOWN_VENDORS`).

## Config Export, Secrets, and SNMP `sysLocation`

- **Status:** Disabled (`supports_backup: false`, `supports_snmp_location: false`). Excluded from `snapshots/backup.rs` and `snapshots/scrub.rs` via capability opt-out in `lint_vendors.py`.

## Firmware Rollout (Stage 3)

- **Status:** Parked under `#1347` production hold; `supports_firmware: false`.

## Known Hardware Quirks

- RouterOS `CHR` has no RouterBOARD `serial-number` and uses `/system license print` `system-id` instead.
- RouterOS 6.49.x SSH host-key compatibility requires lab verification before enabling beyond `CHR` (`#1347`).
