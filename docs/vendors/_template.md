# Vendor Protocol Sheet: `<Vendor Name>`

Copy this template to `docs/vendors/<vendor>.md` before writing Stage 1 code. Record only facts observed from real device captures or vendor API docs. Leave unverified fields marked `Unverified`.

## Summary

- **Registry vendor key:** `<lowercase>`
- **Family:** `<family>`
- **Supported roles:** `<AP | CPE | Router | Switch>`
- **Transport:** `<Pinned TLS (443) | Pinned SSH (22)>`
- **Shipped stages:** Stage 1 (`<status>`), Stage 2 (`<status>`), Stage 3 (`<status>`)

## Discovery and Authentication

- **TLS/SSH certificate or key quirks:** `<e.g., self-signed CA:TRUE, RSA key size, SSH host key algo>`
- **Unauthenticated probe:** `<METHOD /path -> status/body used in polling/vendors.rs::identify()>`
- **Auth mechanism:** `<cookie | header token | Basic | SSH password>`
- **Logout / session cleanup:** `<endpoint, required headers, timeout budget>`
- **Auth refusal signals:** `<lockout, session limit, password-change-required markers>`

## Identity and Role Parsing

- **Identity endpoint(s):** `<GET /path>`
- **Model / SKU resolution:** `<exact field or SKU/generation map; unknown fails closed>`
- **Serial / hardware identity:** `<primary field; fallback rule if serial can be absent>`
- **Role detection:** `<fields distinguishing AP, CPE, Router, Switch>`
- **Firmware version format:** `<raw format and normalization rule>`
- **Interface MACs:** `<endpoint and field>`

## Connected Peers (APs only)

- **Endpoint:** `<GET /path or N/A>`
- **Fields mapped to `AssociatedPeer`:** `mac`, `ipv4`, `model`

## Config Export, Secrets, and SNMP `sysLocation`

- **Export endpoint & size cap:** `<GET /path, MAX_EXPORT>`
- **Required structure check:** `<required top-level keys or N/A>`
- **Secret fields redacted by `snapshots/scrub.rs`:** `<list key patterns/paths>`
- **SNMP `sysLocation` JSON pointers:** `<list exact pointers>`

## Firmware Rollout (Stage 3)

- **Image naming / family pattern:** `<filename rule or Unverified>`
- **Dual-bank / reboot behavior:** `<stage, activate, reconnect pacing or Unverified>`

## Known Hardware Quirks

- `<Firmware version, model, exact behavior observed on lab hardware>`

## Bench Evidence Log

- `<Date | PR/Issue | Model + Firmware | Proof scope (Stage 1/2/3)>`
