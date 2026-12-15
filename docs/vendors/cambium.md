# Vendor Protocol Sheet: Cambium ePMP

## Summary

- **Registry vendor key:** `cambium`
- **Family:** `epmp`
- **Supported roles:** AP (`ePMP 4600`), CPE (`ePMP 4616`)
- **Transport:** Pinned TLS (443)
- **Shipped stages:** Stage 1 (shipped), Stage 2 (held), Stage 3 (held; `devices/cambium/firmware.rs` is test-gated)

## Discovery and Authentication

- **TLS quirks:** Self-signed embedded cert pinned through `read_contract::tls`.
- **Unauthenticated probe:** `GET /js/cambium_sku.js` returns HTTP `200` (other vendors return `404`).
- **Auth mechanism:** LuCI login at `/cgi-bin/luci`, returning session token (`stok`) via redirect `/cgi-bin/luci/;stok=<token>/admin` or JSON body plus session cookie.
- **Logout / session cleanup:** Send explicit `Content-Length: 0` on empty logout `POST` (real ePMP 4.x radios return HTTP `411` without it; `#1501`).
- **Auth refusal signals:** `max_user_number_reached` (session limit), `account is locked ... minute(s) left`, and password-change flags (`changePassword`, `newPasswordRequired`, `password_change_required`, `password_expired`).
- **Return contract:** Legacy `Poll` / `PollError` (grandfathered; do not copy for new vendors).

## Identity and Role Parsing

- **Model / SKU resolution:** SKU table from `/js/cambium_sku.js` on `main`; `#1501` moves to generation-based identification so new ePMP SKUs onboard without per-SKU hardcoding. Unknown models fail closed with `IdentityMismatch`.
- **Serial / hardware identity:** Read from runtime status on ePMP 4.x (`#1501`).
- **Role detection:** AP vs. SM/CPE from runtime status.
- **Interface MACs:** Parsed from runtime status.

## Connected Peers (APs only)

- **Endpoint:** Connected STA status (`rust/src/devices/cambium/peers.rs`).
- **Fields mapped to `AssociatedPeer`:** `mac`, `ipv4`, and connected SM `model` (`#1387`).

## Config Export, Secrets, and SNMP `sysLocation`

- **Export size cap & validation:** `MAX_EXPORT = 1 MiB`. Requires the shared `REQUIRED_EXPORT_SETTINGS` keys across 4600/4616 exports; incomplete exports fail closed (`IncompleteExport` -> `InvalidResponse`).
- **Scrubber wrapper:** Wrapped as `{"_manager_vendor": "cambium", "native": <export>}` and redacted via `snapshots/scrub.rs::scrub_native()`.
- **SNMP `sysLocation` JSON pointers:** `/device_props/snmpSystemLocation`, `/device_props/sysLocation`.

## Firmware Rollout (Stage 3)

- **Status:** Unverified on dev bench; `supports_firmware: false` and excluded in `rust/src/firmware/rollout/mod.rs`.

## Known Hardware Quirks

- Empty logout `POST` requires `Content-Length: 0` to avoid HTTP `411` on ePMP 4.x (`#1501`).
- Session-limit and account-lockout responses arrive inside JSON `msg` or HTML bodies rather than standard HTTP `429`.
- Connected SM model names must be parsed from ePMP status fields (`#1387`).
