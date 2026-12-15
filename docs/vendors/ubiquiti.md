# Vendor Protocol Sheet: Ubiquiti Wave

## Summary

- **Registry vendor key:** `ubiquiti`
- **Family:** `wave`
- **Supported roles:** AP (`Wave-AP`, `Wave-AP-Micro`), CPE (`Wave-Nano`)
- **Transport:** Pinned TLS (443)
- **Shipped stages:** Stage 1 (shipped), Stage 2 (held), Stage 3 (held; `devices/wave/firmware.rs` is legacy split)

## Discovery and Authentication

- **TLS quirks:** Self-signed embedded cert pinned through `read_contract::tls`.
- **Unauthenticated probe:** `GET /api/v1.0/public/device` returns HTTP `200` (probed first in `polling/vendors.rs::identify()`).
- **Auth mechanism:** Header token (`x-auth-token`) over pinned HTTPS.
- **Logout / session cleanup:** Best-effort logout within `LOGOUT_BUDGET` (`250 ms`).
- **Return contract:** Legacy `WaveReadOutcome` / `WaveReadError` (grandfathered; do not copy for new vendors).

## Identity and Role Parsing

- **Identity endpoint:** `GET /api/v1.0/device` (`identification.family`, `identification.model`, `identification.serialNumber`, `identification.mac`, `identification.firmwareVersion`).
- **Serial / hardware identity:** Non-empty `identification.serialNumber` wins. When omitted (observed on real `Wave-AP-Micro`), a validated unicast `identification.mac` read after pinned TLS + authenticated login is stored as `wave-mac:<UPPERCASE-COLON-MAC>` (`#1379`). Never use peer/bridge MACs as identity.
- **Role detection:** Enabled wireless interfaces in export (`#1381`).
- **Interface MACs:** Validated unicast `identification.mac`.

## Connected Peers (APs only)

- **Endpoint:** Wave AP station statistics (`rust/src/devices/ubiquiti/read/peers.rs`, `#1386`, `#1504`).
- **Fields mapped to `AssociatedPeer`:** `mac`, `ipv4`, `model`.

## Config Export, Secrets, and SNMP `sysLocation`

- **Export size cap & validation:** `MAX_BODY = 1 MiB`. Requires `system`, `wireless`, and `network`; `services` is optional because real Wave firmware can omit it (`#1381`).
- **Scrubber wrapper:** Wrapped as `{"_manager_vendor": "ubiquiti", "native": <export>}` and redacted via `snapshots/scrub.rs::scrub_native()`.
- **SNMP `sysLocation` JSON pointers:** `/services/snmpAgent/location`, `/system/location`.

## Firmware Rollout (Stage 3)

- **Status:** Unverified on dev bench; `supports_firmware: false` and excluded in `rust/src/firmware/rollout/mod.rs`.

## Known Hardware Quirks

- Real `Wave-AP-Micro` firmware omits `identification.serialNumber` and exposes only `identification.mac` (`#1379`).
- Real Wave config exports can omit the `services` object and place location under `/system/location` (`#1381`).
- Live Wave APs report platform identifiers such as `MGMP.ipq807x` on authenticated reads.
