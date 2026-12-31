# Vendor Protocol Sheet: Tachyon Networks

For detailed recovery signals, bridge tables, and dual-address behavior, see [docs/tachyon-expected-behavior.md](../tachyon-expected-behavior.md).

## Summary

- **Registry vendor key:** `tachyon`
- **Family:** `tachyon`
- **Supported roles:** AP, CPE, Switch (`TNS-100` registered for read-only poll, backup, and SNMP location)
- **Transport:** Pinned TLS (443)
- **Shipped stages:** Stage 1 (shipped for `TNA-301`, `TNA-303X`, `TNA-303L-65`, `TNS-100`; preliminary read-only for `TNA-303L-65-LIB`, `TNA-305A`, `TNA-305X`), Stage 2 (shipped for `TNA-301`, `TNA-303X`, `TNA-303L-65`), Stage 3 (lab-proven and shipped for `TNA-301`, `TNA-303X`, `TNA-303L-65`)

## Discovery and Authentication

- **TLS:** `read_contract::tls` supports pinned self-signed certificates, including those with `CA:TRUE`.
- **Unauthenticated probe:** Fallback probe in `polling/vendors.rs::identify()` via `tachyon_reader::identify()` after Ubiquiti and Cambium return `404`.
- **Auth mechanism:** Session cookie (`SET_COOKIE` / `COOKIE`) over pinned HTTPS.
- **Return contract:** Canonical `Result<ReadOutcome, ReadError>`.

### TLS certificates and handshake signatures

| Hardware and firmware | Self-signed leaf observed on hardware | TLS 1.2 handshake signature |
| --- | --- | --- |
| Radio through `1.15.1` (stable `1.15.1.55177`) | Stock X.509 v1, RSA-1024, no extensions. `O=8DEVICES UAB`, `CN=8DEVICES Products Root CA` | `rustls` negotiates `rsa_pss_rsae_sha384` (`SignatureScheme::RSA_PSS_SHA384`). Default `openssl s_client` negotiates `rsa_pss_rsae_sha256` (`SignatureScheme::RSA_PSS_SHA256`). |
| Radio from `1.15.2` (beta `1.15.2.55273`) | Per-device certificate. `O=Tachyon Networks Inc`, `CN=<serial>` | Not recorded |
| `TNS-100` switch | X.509 v1, RSA-1024 | `RSA_PKCS1_SHA256` |

On `1.15.1.55177`, the client's `signature_algorithms` order matters.
`rustls` offers `RSA_PSS_SHA512`, `RSA_PSS_SHA384`, then `RSA_PSS_SHA256`.
The 1024-bit key cannot fit a TLS RSA-PSS signature with SHA-512, so the
radio selects SHA-384. [Test both client orders](../vendor-onboarding.md#tls-checks-before-driver-development-and-deployment).

Every upgrade or downgrade between `1.15.1` and `1.15.2` changes the radio's
TLS leaf certificate on reboot. Steady-state polls and config writes fail
closed on `certificate_changed`.

In [#1523](https://github.com/sixtyops/manager/pull/1523), Manager can rotate
the pin only during an active firmware attempt that the operator armed.
Manager must first prove reboot and authenticate the radio. The reported
serial, model, vendor and running version must match `verified_serial`,
`model`, `vendor` and `target_version` exactly. Manager logs
`device.tls_pin.rotated_during_firmware` in the audit log when it rotates the pin.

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

Stage 3 support remains preliminary for `TNA-303L-65-LIB`, `TNA-305A`,
`TNA-305X`, and `TNS-100`. Manager does not enable firmware rollout for these models.

- **Image naming / family pattern:** `tna-30x-` for `TNA-301`, `TNA-302`, `TNA-303X`; `tna-303l-` for `TNA-303L`, `TNA-303L-65`.
- **Bank and timeout:** Manager updates one bank by default. Staging times out after 300 seconds.

### TNA-303L-65 bench proof

On 2026-12-21, a hardware-key-armed rollout upgraded the dedicated lab `TNA-303L-65` CPE
from `1.15.1.8541` to `1.15.2.8648`. The test ran on
sixtyops manager dev at commit
`5d3e8c64d18682e1434712dfaa26e326a346cbe7`. Device address, host alias, and hardware
serial stay in the private lab access record per [dev-hardware-validation.md](../dev-hardware-validation.md#private-access-records).
See the [bench result](https://github.com/sixtyops/manager/pull/1682#issuecomment-7918235458).

| Evidence | Result |
| --- | --- |
| Verified serial | Matched private lab record (redacted) |
| Image | `tna-303l-1.15.2-r8648-20261202-sysupgrade.bin` |
| SHA-256 | `bda2d0a24dbb9a3d1a74e1860f0411235080e6d78f9048b5ed533b08211bd890` |
| Rollout, grant, and attempt lifecycle | `staging` → `activating` → `reconnecting` → `succeeded` with outcome `verified` |
| Live `/cgi.lua/bootbank` | Active bank 2 ran `1.15.2 rev 8648`. Backup bank 1 retained `1.15.1 rev 8541`. |
| Two consecutive Manager read-backs | Both verified `1.15.2.8648` with `measured_status=online` and `last_error=None`. |

### Update and reboot sequence

**Never send `POST /cgi.lua/reboot` after `POST /cgi.lua/update`.** A second
reboot interrupts the flash or bank switch. See
[#1522](https://github.com/sixtyops/manager/issues/1522).

1. Read `system.uptime` from `GET /cgi.lua/status?type=system` and save it as the baseline.
2. Send `POST /cgi.lua/update` with `{"reset":false,"force":false}`. The radio flashes the inactive bank and reboots.
3. Wait for a connection drop or `system.uptime < baseline` to prove reboot.
4. Only then verify the active bank and running firmware version.

## Known Hardware Quirks

- Upgrading 60 GHz modem firmware can switch the AP management bridge MAC between Ethernet and radio MAC, changing its DHCP IP (`#777`, `#822`, `#834`).
- `firmux` versions can arrive with `rev` spacing instead of dotted notation (`#1398`).
