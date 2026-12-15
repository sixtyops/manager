# Vendor Protocol Sheet: Tachyon Networks

For detailed recovery signals, bridge tables, and dual-address behavior, see [docs/tachyon-expected-behavior.md](../tachyon-expected-behavior.md).

## Summary

- **Registry vendor key:** `tachyon`
- **Family:** `tachyon`
- **Supported roles:** AP, CPE (Switch `TNS-100` in progress under `#1506` / `#1507`)
- **Transport:** Pinned TLS (443)
- **Shipped stages:** Stage 1 (shipped), Stage 2 (shipped for `TNA-301`, `TNA-303X`, `TNA-303L-65`), Stage 3 (shipped for `TNA-301`, `TNA-303X`)

## Discovery and Authentication

- **TLS quirks:** Embedded self-signed certs (`CA:TRUE` supported by `read_contract::tls`). TNS-100 v1 uses RSA-1024 (`#1506`).
- **Unauthenticated probe:** Fallback probe in `polling/vendors.rs::identify()` via `tachyon_reader::identify()` after Ubiquiti and Cambium return `404`.
- **Auth mechanism:** Session cookie (`SET_COOKIE` / `COOKIE`) over pinned HTTPS.
- **Return contract:** Canonical `Result<ReadOutcome, ReadError>`.

## Identity and Role Parsing

- **Identity endpoints:** `GET /cgi.lua/status?type=system`, `type=wireless`, `type=interfaces`.
- **Model / SKU resolution:** `system.model` matched against `SUPPORTED_MODELS`.
- **Serial / hardware identity:** `system.serial`.
- **Role detection:** `wireless.vaps[].operationMode` (AP vs. CPE).
- **Firmware version format:** `system.version.firmux`; normalize `major.minor.patch rev build` to dotted `major.minor.patch.build` (`#1398`).
- **Interface MACs:** `interfaces.<name>.mac_address`.

## Connected Peers (APs only)

- **Endpoint:** `GET /cgi.lua/status?type=wireless,zones` (`wireless.peers[]`).
- **Fields mapped to `AssociatedPeer`:** `mac`, `ipv4`, `model`.

## Config Export, Secrets, and SNMP `sysLocation`

- **Export format:** Native Tachyon JSON (handled directly by `snapshots/scrub.rs::scrub()`, without `_manager_vendor` wrapper).
- **Secret fields redacted:** `system` accounts and SNMP v2/v3 communities and passwords (`/services/snmp/community`, `v2_ro_community`, `v2_rw_community`, `v2/ro/community`, `v2/rw/community`, `v3/ro/password`, `v3/rw/password`).
- **SNMP `sysLocation` JSON pointers:** `/services/snmp/location`, `/system/location`, `/general/location`.

## Firmware Rollout (Stage 3)

- **Image naming / family pattern:** `tna-30x-` for `TNA-301`, `TNA-302`, `TNA-303X`; `tna-303l-` for `TNA-303L`, `TNA-303L-65`.
- **Dual-bank / reboot behavior:** Single-bank default, 300s stage timeout (`#1398`), verify active bank + running version after reboot.

## Known Hardware Quirks

- Upgrading 60 GHz modem firmware can switch the AP management bridge MAC between Ethernet and radio MAC, changing its DHCP IP (`#777`, `#822`, `#834`).
- `firmux` versions can arrive with `rev` spacing instead of dotted notation (`#1398`).
