# Vendor Protocol Sheet: Cambium ePMP

## Summary

- **Registry vendor key:** `cambium`
- **Families:** `epmp-ac`, `epmp-ax`
- **Supported roles:** AP and CPE on both generations
- **Transport:** Pinned TLS (443)
- **Shipped stages:** Stage 1 (shipped), Stage 2 (held), Stage 3 (lab-verified and shipped for `ePMP AC` via `devices/cambium/firmware.rs`; held for `ePMP AX`)

## Discovery and Authentication

- **TLS quirks:** Self-signed embedded cert pinned through `read_contract::tls`.
- **Unauthenticated probe:** `GET /js/cambium_sku.js` returns HTTP `200` (other vendors return `404`).
- **Auth mechanism:** LuCI login at `/cgi-bin/luci`, returning session token (`stok`) via redirect `/cgi-bin/luci/;stok=<token>/admin` or JSON body plus session cookie.
- **Logout / session cleanup:** Send explicit `Content-Length: 0` on empty logout `POST` (real ePMP 4.x radios return HTTP `411` without it; `#1501`).
- **Auth refusal signals:** `max_user_number_reached` (session limit), `account is locked ... minute(s) left`, and password-change flags (`changePassword`, `newPasswordRequired`, `password_change_required`, `password_expired`).
- **Return contract:** Legacy `Poll` / `PollError` (grandfathered; do not copy for new vendors).

## Identity and Role Parsing

- **Model / SKU resolution:** Use `/js/cambium_sku.js` for the initial generation. A recognized `cambiumHWModel` overrides that hint after login. Reject legacy 802.11n models.
- **Serial / hardware identity:** Read from runtime status on ePMP 4.x (`#1501`).
- **Role detection:** AP vs. SM/CPE from runtime status.
- **Interface MACs:** Parsed from runtime status.

## Connected Peers (APs only)

- **Endpoint:** Connected STA status (`rust/src/devices/cambium/peers.rs`).
- **Fields mapped to `AssociatedPeer`:** `mac`, `ipv4`, and connected SM `model` (`#1387`).

## Config Export, Secrets, and SNMP `sysLocation`

- **Export size cap & validation:** `MAX_EXPORT = 1 MiB`. Requires the shared `REQUIRED_EXPORT_SETTINGS` keys across 4600/4616 exports; incomplete exports fail closed (`IncompleteExport` -> `InvalidResponse`).
- **Scrubber wrapper:** Wrapped as `{"_manager_vendor": "cambium", "native": <device_props>}` and redacted via `snapshots/scrub.rs::scrub_native()`.
- **SNMP `sysLocation` JSON pointers:** `/native/snmpSystemLocation`, `/native/sysLocation`.

## Firmware catalog

Manager reads [Cambium's public ePMP manifest](https://device-image.cloud.cambiumnetworks.com/ePMP/device-software.manifest)
without credentials. The built-in source lists stable releases for all 10
ePMP variants. Use manual upload or an internal mirror for betas and release
candidates (RCs). A catalog entry does not authorize a device update.

## Firmware Rollout (Stage 3)

In [the registry](../../rust/src/devices/registry.rs), `ePMP AC` sets `supports_firmware: true` (lab-verified), while `ePMP AX` keeps `supports_firmware: false`. Each firmware release still requires operator approval and hardware-key arming. These lab stepping-stone observations do not by themselves authorize a fleet rollout.

### ePMP AC stepping stones

Select the upload path by **running version**. The AP reached 5.12.0 through
`LegacyUpload` and left it through `UploadThenTrigger`.

| Role | Running version and fixture | Capture bytes | Keys | Added / removed | Target | Upload path |
| --- | --- | ---: | ---: | --- | --- | --- |
| AP | [4.6.2STA](fixtures/cambium/epmp-ac/ap-4.6.2STA.json) | 9,102 | 253 | Baseline | 4.7.1 | `LegacyUpload` |
| AP | [4.7.1](fixtures/cambium/epmp-ac/ap-4.7.1.json) | 9,102 | 253 | None | 4.8 | `LegacyUpload` |
| AP | [4.8](fixtures/cambium/epmp-ac/ap-4.8.json) | 10,098 | 286 | +36 / -3 | 5.7.2 | `LegacyUpload` |
| AP | [5.7.2](fixtures/cambium/epmp-ac/ap-5.7.2.json) | 10,098 | 286 | None | 5.10.3 | `LegacyUpload` |
| AP | [5.10.3](fixtures/cambium/epmp-ac/ap-5.10.3.json) | 10,326 | 293 | +7 / -0 | 5.12.0 | `LegacyUpload` |
| AP | [5.12.0](fixtures/cambium/epmp-ac/ap-5.12.0.json) | 10,830 | 308 | +15 / -0 | 5.13.0-RC28 | `UploadThenTrigger` |
| AP | [5.13.0-RC28](fixtures/cambium/epmp-ac/ap-5.13.0-RC28.json) | 10,995 | 313 | +5 / -0 | None | End of run |
| CPE | [5.11.1](fixtures/cambium/epmp-ac/cpe-5.11.1.json) | 11,829 | 341 | Baseline | 5.12.0 | `UploadThenTrigger` |
| CPE | [5.12.0](fixtures/cambium/epmp-ac/cpe-5.12.0.json) | 11,829 | 341 | None | 5.13.0-RC28 | `UploadThenTrigger` |
| CPE | [5.13.0-RC28](fixtures/cambium/epmp-ac/cpe-5.13.0-RC28.json) | 11,781 | 340 | +0 / -1 | None | End of run |

- `LegacyUpload` used `local_upload_image` and took about 123 to 159 seconds.
- `UploadThenTrigger` used `upload_sw_image_local` followed by an explicit
  trigger. Runs took about 123 to 133 seconds.
- On 4.6.2STA, send both web UI cookies (`stok_443` and `usernameType_443`)
  on logout. Omitting them leaks the session.
- The 4.8.0 image reports `4.8` after reboot. Compare these as the same version.
- The AP kept the same TLS pin from 4.6.2STA through 5.13.0-RC28.

### Backup key changes

Sizes include the original Manager snapshot metadata. The AP snapshots grew
from 8.9 KiB to 9.9 KiB, then about 10 KiB and 11 KiB. Fixtures contain only
the scrubbed `config_json.native` object. Counts compare its top-level keys
with the previous capture for the same role. Use these fixtures for schema
comparisons only. Never restore them to a radio.

#### AP 4.8

Added (36)

```text
cambiumNSSAcceleratedConn
cambiumNSSAcceleratedIPv4Conn
cambiumNSSAcceleratedIPv6Conn
cambiumSSHServerDeprecatedAlgorithms
cambiumTR069Enable
cambiumTR069Port
dfsAlternative1CenterFrequency
dfsAlternative2CenterFrequency
dpiEnable
dpiLogComponents
dpiLogLevel
dpiQoSAppRulesTable
dpiQoSEnable
networkLan2MTU
networkLanAdvertise
networkLanIPv6AddressType
networkLanIPv6DHCPServer
networkLanMTU
networkWanIPv6LocalInterfaceId
snmpAgentPort
snmpLinkTrapEnable
snmpRemoteAccess
syslogServerLogCLISH
syslogServerPortFirst
syslogServerPortFourth
syslogServerPortSecond
syslogServerPortThird
watchdogRFCountThreshold
watchdogRFEnable
watchdogRFRSSIThreshold
watchdogRFSNRThreshold
wirelessInterface2SuRxBfOff
wirelessInterfaceCipher
wirelessInterfaceSuRxBfOff
wirelessRadioTransmissionOptimization
wirelessStaIsolate
```


Removed (3)

```text
cambiumLicenseServerEnable
wirelessEPTPPPDUDuration
wirelessRateMaxMCS
```

#### AP 5.10.3

Added (7)

```text
mgmtIFGateway
networkBridgeDNSIPAddrPrimary
networkBridgeDNSIPAddrSecondary
networkBridgeGatewayIP
networkWanGatewayIP
wirelessInterface2KeepAliveEPTPEnable
wirelessInterface2KeepAliveEnable
```

#### AP 5.12.0

Added (15)

```text
asymBwEnable
cambiumTR069ACSPassword
cambiumTR069ACSURL
cambiumTR069ACSUsername
cambiumTR069Interval
syslogServerTypeFirst
syslogServerTypeFourth
syslogServerTypeSecond
syslogServerTypeThird
systemPasswdCheckClass
systemPasswdCheckLastUsed
systemPasswdCheckUserName
watchdogReconnectPrimaryAPRescanTime1
watchdogReconnectPrimaryAPRescanTime2
wirelessMIRSTAProfileNumber
```

#### AP 5.13.0-RC28

Added (5)

```text
networkWanPPPoECompression
networkWanPPPoEEncryption
spectralMonitorRadioScanEnable
wirelessInterface2PTPMode
wirelessTDDNotGroupable
```

#### CPE 5.13.0-RC28

Removed (1)

```text
wirelessInterfaceReconnectPrimaryAPScanBG
```

## Known Hardware Quirks

- Empty logout `POST` requires `Content-Length: 0` to avoid HTTP `411` on ePMP 4.x (`#1501`).
- Session-limit and account-lockout responses arrive inside JSON `msg` or HTML bodies rather than standard HTTP `429`.
- Connected SM model names must be parsed from ePMP status fields (`#1387`).
