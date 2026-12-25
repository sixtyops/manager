# Vendor Protocol Sheet: Ubiquiti Wave

## Summary

- **Registry vendor key:** `ubiquiti`
- **Family:** `wave`
- **Supported roles:** AP (`Wave-AP`, `Wave-AP-Micro`), CPE (`Wave-Nano`)
- **Transport:** Pinned TLS (443)
- **Shipped stages:** Stage 1 (shipped), Stage 2 (held), Stage 3 (lab-verified and shipped for `Wave-AP-Micro`; held for `Wave-Nano` and `Wave-AP`; `devices/wave/firmware.rs` is legacy split)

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

In [the registry](../../rust/src/devices/registry.rs), `Wave-AP-Micro` sets `supports_firmware: true` (lab-verified), while `Wave-Nano` and `Wave-AP` keep `supports_firmware: false`. Each firmware release still requires operator approval and hardware-key arming. These lab observations do not by themselves authorize a fleet rollout.

### Wave AP Micro stepping stones

| Running version | Next version tested | Manager backup |
| --- | --- | --- |
| 4.1.0 | 4.1.2 | [4.1.0](fixtures/ubiquiti/wave/ap-micro-4.1.0.json) |
| 4.1.2 | 4.1.3-RC2 | [4.1.2](fixtures/ubiquiti/wave/ap-micro-4.1.2.json) |
| 4.1.3-RC2 | End of run | [4.1.3-RC2](fixtures/ubiquiti/wave/ap-micro-4.1.3-RC2.json) |

The TLS pin stayed the same on both upgrades. Flash and reboot took about
148 seconds end to end. Recognize `idle` from `GET /api/v1.0/system/upgrade`.
After upload, hold on `idle`. It does not confirm that the image staged.

The radio exports `system.cfg` as plain text. Do not parse that file as JSON.
The linked JSON fixtures contain the scrubbed `config_json.native` object
from each Manager backup. All three had the same keys.

### Identify the running platform

After a verified poll and logout, check the debug event
`ubiquiti.running_platform`. The reader checks the build in authenticated
`GET /api/v1.0/device` against the short `identification.firmwareVersion`.
If `identification.firmware` is missing, malformed, unknown or inconsistent,
the event reports `unknown`. Inventory keeps the short version.

The [Wave catalog source](../../rust/src/firmware/sources/wave.rs) uses
MGMP for the AP and AP Micro and GMC for the Nano. Check each radio directly.
An AP Micro reported `MGMP.ipq807x` and listed MGMP in
`capabilities.device.supportedFirmwares[]`. Its peer report showed
`GMC.ipq5018`. A peer report alone cannot verify the CPE platform.

The reader also recognizes `GMP.ipq806x` for diagnostics. The catalog
excludes GMP. Check [the 4.1.2 withdrawal](https://uisp.community.ui.com/releases/Wave-PTMP-PTP-4-1-2/4889b22a-24f0-4e06-98a0-a7437e1def31)
before selecting an image. A successful poll cannot prove traffic flow.

## Known Hardware Quirks

- Real `Wave-AP-Micro` firmware omits `identification.serialNumber` and exposes only `identification.mac` (`#1379`).
- Real Wave config exports can omit the `services` object and place location under `/system/location` (`#1381`).
