# Vendor Onboarding Guide

**Result first:** Reuse Manager's shared contracts (`registry.rs`, `read_contract::tls`, `read_contract::ssh`, `snapshots/scrub.rs`, the single write executor, and `firmware::dispatch`). Do not build per-vendor TLS clients, custom outcome/error wrappers, duplicate model lists, or vendor-specific Add Radio fields. `scripts/lint_vendors.py` blocks those deviations mechanically.

Start with [.claude/skills/vendor-driver/SKILL.md](../.claude/skills/vendor-driver/SKILL.md) for Track A (new model, 1 PR) vs. Track B (new vendor, 3 stages). For live dev-host testing and hardware access, follow [dev-hardware-validation.md](dev-hardware-validation.md).

## Vendor add requirements

Apply these checks to every vendor and hardware family.

1. Follow the [hardware SOP](dev-hardware-validation.md). Under an authorized
   run brief, step the same lab radio through each major release and required
   intermediate version. Repeat for each role with a different upgrade path.
2. Record each source and target version in the vendor sheet. Check login,
   logout, TLS negotiation, certificate and pin changes, upload and activation,
   reboot time, running version and config export format. Compare backup keys
   with the previous version on that radio.
3. Commit one scrubbed config backup per family, role and tested version under
   `docs/vendors/fixtures/<vendor>/<family>/`. Use JSON or the vendor's native
   format. Link each fixture from the matrix. Keep raw captures outside Git.
4. Remove capture metadata, credentials, hashes, keys and certificates. Replace
   identifiers, names, locations and addresses with synthetic values. Use
   TEST-NET addresses and documentation MACs. Check keys and values for private
   data and compare the structure with the capture before staging.

## 1. Vendor Status Matrix

Check [the registry](../rust/src/devices/registry.rs) in the build under test for model capabilities. Do not flip a capability flag to `true` until live bench proof with two read-backs exists for that exact model.

| Vendor | Family | Models in this revision | Roles | Transport | Stage 1 (Poll / Backup / SNMP) | Stage 2 (Config Write) | Stage 3 (Firmware) | Spec Sheet |
| --- | --- | --- | --- | --- | --- | --- | --- | --- |
| `tachyon` | `tachyon`, `tna-305`, `tns-100` | `TNA-301`, `TNA-303X`, `TNA-303L-65`; preliminary read-only `TNA-303L-65-LIB`, `TNA-305A`, `TNA-305X`; switch `TNS-100` | AP, CPE (`TNA-*`); Switch (`TNS-100`) | Pinned TLS | Poll, backup, SNMP, peers (radios); poll, backup, SNMP (`TNS-100`) | Proven (`TNA-301`, `TNA-303X`, `TNA-303L-65`); held (`false`) for others | Proven (`TNA-301`, `TNA-303X`, `TNA-303L-65`); held (`false`) for others | [tachyon.md](vendors/tachyon.md) |
| `cambium` | `epmp-ac`, `epmp-ax` | `ePMP AC`, `ePMP AX` | AP, CPE | Pinned TLS | Poll, backup, SNMP, peers | Held (`false`) | Proven (`ePMP AC`); held (`false`) for `ePMP AX` | [cambium.md](vendors/cambium.md) |
| `ubiquiti` | `wave` | `Wave-AP-Micro`, `Wave-Nano`, `Wave-AP` | AP, CPE | Pinned TLS | Poll, backup, SNMP, peers | Held (`false`) | Proven (`Wave-AP-Micro`); held (`false`) for `Wave-Nano`, `Wave-AP` | [ubiquiti.md](vendors/ubiquiti.md) |
| `mikrotik` | `routeros` | `CHR`, `E60iUGS` (hEX S) | Router | Pinned SSH, legacy REST for CHR only | Poll only (`supports_backup: false`, `supports_snmp_location: false`) | Held (`false`) | Held (`false`) | [mikrotik.md](vendors/mikrotik.md) |

In-flight structural refactors to coordinate with before adding a new vendor:
- [#1509](https://github.com/sixtyops/manager/pull/1509) removes the remaining MikroTik REST path.

## 2. Integration Touchpoint Matrix

Use this table instead of grepping the repository. Every stage lists the exact files and invariants.

### Stage 1a — Read-Only Poll and Discovery

| File | What to add | Enforced by |
| --- | --- | --- |
| `rust/src/devices/registry.rs` | Add lowercase vendor to `SUPPORTED_VENDORS` and each model to `SUPPORTED_MODELS`. Keep `supports_config_write: false` and `supports_firmware: false`. Update registry unit tests. | `lint_vendors.py`, `cargo test --lib devices::` |
| `rust/src/devices/<vendor>/` | Implement `poll(...) -> Result<ReadOutcome, ReadError>` using `crate::read_contract::tls` or `crate::read_contract::ssh`. | `lint_vendors.py` (`[vendor-dir-layout]`, `[vendor-tls-bypass]`, `[vendor-custom-contract]`) |
| `rust/src/lib.rs` | Mount the module (`#[path = "devices/<vendor>/mod.rs"] pub(crate) mod <vendor>;`). | `cargo test` |
| `rust/src/queue/poll.rs` | Poll SQL (`poll_sql()`) generates automatically from `SUPPORTED_MODELS` and `ModelSpec.roles`; verify with registry conformance tests. | `lint_vendors.py` (`[vendor-poll-sql]`), `cargo test --lib devices::` |
| `rust/src/polling/vendors.rs` | Add the unauthenticated probe in `identify()` (if HTTPS) or transport dispatch in `on_transport()`, plus the known-vendor arm in `read()`. | `lint_vendors.py` (`[vendor-polling]`) |
| `web/src/lib/api.js` | Add display name to `VENDOR_LABEL`. Never add vendor fields to the Add Radio form. | `lint_vendors.py` (`[vendor-ui-label]`), `lint_ui.py` |
| `docs/vendors/<vendor>.md` | Fill out [docs/vendors/_template.md](vendors/_template.md) with captured endpoints and quirks. | Review gate |

### Stage 1b — Config Backup, Secret Scrubbing, and SNMP `sysLocation`

Skip this stage only when every model for the vendor sets `supports_backup: false` and `supports_snmp_location: false` (as for MikroTik CHR and E60iUGS).

| File | What to add | Enforced by |
| --- | --- | --- |
| `rust/src/snapshots/backup.rs` | Add vendor to the `vendor IN (...)` SQL query and dispatch export read in the backup runner. Wrap non-Tachyon exports as `{"_manager_vendor": "<vendor>", "native": <export>}`. | `lint_vendors.py` (`[vendor-backup]`) |
| `rust/src/snapshots/scrub.rs` | Add vendor to the `_manager_vendor` `matches!` allowlist in `scrub()` and add native JSON pointers to `extract_snmp_location()`. Prove zero surviving secrets in unit tests. | `lint_vendors.py` (`[vendor-scrub-native]`, `[vendor-snmp-location]`) |
| `rust/src/devices/registry.rs` | Add vendor SNMP fixture to `snmp_location_fixtures_match_registered_capabilities`. | `cargo test --lib devices::` |

### Stage 1c — Connected Peer / Automatic CPE Onboarding (Radio APs only)

| File | What to add | Enforced by |
| --- | --- | --- |
| `rust/src/devices/<vendor>/` | Populate `Identity.peers: Option<Vec<AssociatedPeer>>` with radio MAC, optional IPv4, and optional model. | Driver tests |
| `rust/src/polling/cpe_onboarding.rs` | Add radio-capable vendor to `KNOWN_VENDORS`. Keep router-only vendors out. | `lint_vendors.py` (`[vendor-cpe-onboarding]`) |

### Stage 2 — Standards Drift, Presets, and Safe Config Writes

| File | What to add | Enforced by |
| --- | --- | --- |
| `rust/src/standards/drift/eval.rs` | Map native scrubbed config paths for `ntp`, `syslog`, `snmp`. | `cargo test` |
| `rust/src/standards/presets/mod.rs` | Add proven association modes if applicable. | `cargo test` |
| `rust/src/standards/capability/` | Add sanitized capability profile only after dev-bench apply proof with two read-backs. See [standards/capability/README.md](../rust/src/standards/capability/README.md). | Review + bench gate |
| Single write executor | Wire writes through Manager's existing write executor (`rust/src/executor/`). Never add SQLite queries or arming bypasses inside `rust/src/devices/`. | `lint_vendors.py` (`[vendor-driver-boundary]`) |

### Stage 3 — Firmware Rollout Driver

| File | What to add | Enforced by |
| --- | --- | --- |
| `rust/src/firmware/eligibility.rs` & `catalog.rs` | Image family naming, version normalization, and target-version ordering. See [firmware/README.md](../rust/src/firmware/README.md). | `cargo test` |
| `rust/src/firmware/dispatch/` | Stage, activate, reconnect pacing, and post-reboot read-back. | Bench proof on exact head |
| `rust/src/firmware/rollout/mod.rs` | Remove explicit vendor/family exclusion only after bench proof and flip `supports_firmware: true` in `registry.rs`. | `cargo test`, bench gate |

## 3. Discovery, Transport, and Role-Isolation Contract

1. **Zero-credential first contact:** With `target.approved_pin == None`, call `tls::capture` or `ssh::capture` and return `Ok(ReadOutcome::TrustPending(pin))`. Send no HTTP request and no credentials before operator approval.
2. **One pinned endpoint and one deadline:** `polling/vendors.rs::identify()` builds one pinned TLS client (`tls::client(Some(pin))`) and runs all public probes inside one `tokio::time::timeout_at(target.deadline, ...)`.
3. **Strict probe fallthrough:** Only HTTP `404` permits trying the next vendor in `identify()`. Return `ReadError::Authentication` on `401`/`403`, `ReadError::Redirect` on `3xx`, and `ReadError::InvalidResponse` on any other status. Place unambiguous public JSON/asset probes ahead of fallback probes.
4. **Shared TLS and SSH verifiers:** Reuse `crate::read_contract::tls` (which handles pinned self-signed `CA:TRUE` embedded certs) and `crate::read_contract::ssh`. Never construct a custom `reqwest::ClientBuilder` or `ServerCertVerifier` in a vendor module.
5. **Role and credential isolation:** Isolate non-radio roles (`Role::Router`, future `Role::Switch`) from radio discovery. Peer discovery uses parent AP credentials and must fail closed (`ReadError::IdentityMismatch`) before logging into a router.
6. **IP change and certificate rotation:** A changed cert or SSH host key must return `ReadError::CertificateChanged` and clear approval. Never auto-repin during discovery, polling or config writes. See the [Tachyon firmware recovery checks](vendors/tachyon.md#tls-certificates-and-handshake-signatures).

## 4. Driver Interface and Error-Mapping Rules

- **Canonical reader signature:** New vendor readers MUST return `Result<ReadOutcome, ReadError>` directly, matching `tachyon` and `mikrotik`.
  - *Legacy debt not to copy:* `cambium/read.rs` (`Poll` / `PollError`) and `ubiquiti/read.rs` (`WaveReadOutcome` / `WaveReadError`) predate this rule and require adapter boilerplate in `polling/vendors.rs`. Do not introduce new `*ReadOutcome`, `*ReadError`, or `*PollError` enums.
- **Error mapping:** Map account lockout, session limits, and password-change-required responses to `ReadError::Authentication`; oversized bodies to `ReadError::ResponseTooLarge`; malformed JSON/HTML or incomplete exports to `ReadError::InvalidResponse`; unknown SKU/model/role/serial mismatches to `ReadError::IdentityMismatch`.
- **Native config export wrapper:** Wrap non-Tachyon config exports as `{"_manager_vendor": "<vendor>", "native": <json>}` so `snapshots/scrub.rs::scrub_native()` redacts secrets uniformly.
- **Bounded reads and file size:** Cap every HTTP response body (`MAX_BODY` / `MAX_EXPORT`) and keep each production `.rs` file under 600 lines (split `identity.rs`, `peers.rs`, `sku.rs`, `diag.rs` as needed).
- **One directory per vendor:** Put all modules for a vendor under `rust/src/devices/<vendor>/`. Do not split one vendor across two top-level directories (the existing `ubiquiti/` + `wave/` split is grandfathered debt).

## 5. Fixtures, Fakes, and Acceptance Testing Playbook

1. **Unit fixtures:** Store redacted payloads under `rust/src/devices/<vendor>/fixtures/`. Scrub every password, SNMP community, private key, and unapproved serial before commit. Cover AP, CPE (or Router), identity fallback, and secret-rich config export.
2. **Required unit tests per vendor:**
   - Zero-credential pin capture returns `TrustPending` and sends no credentials.
   - Unknown model/SKU or mismatched serial fails closed with `IdentityMismatch`.
   - Secret scrubber test inserts live-looking secrets into the fixture and asserts zero survive.
   - SNMP `sysLocation` test checks native + nested shapes and returns `None` on blank/missing values.
3. **Loopback fakes:**
   - Add an unauthenticated probe + minimal poll handler to `rust/src/polling/discovery_fake.py` and cover it in `rust/src/polling/discovery_tests.rs`.
   - Add an acceptance fake under `acceptance/fakes/<vendor>.py` and wire it into `acceptance/test_multi_vendor_read.py` so CI verifies discovery, pin capture, and backup over loopback without hardware.

## 6. Live-Device Capture and Bench-Proof Runbook

Before writing Stage 1 code for a new vendor, follow [dev-hardware-validation.md](dev-hardware-validation.md) and capture read-only samples from one lab device:
1. TLS certificate chain or SSH host key (note RSA key size, self-signed `CA:TRUE`, and port).
2. Unauthenticated public probe response (and confirm `404` on other vendors' probe paths).
3. Login request/response (cookie vs. bearer header vs. Basic auth; logout headers such as `Content-Length: 0`; lockout/session-limit responses).
4. Identity fields (model/SKU, serial or EEPROM MAC fallback, role, firmware version string, interface MACs).
5. Connected peers/stations endpoint (for APs) and native config export (mark every secret field and `sysLocation` path).

Record all findings in `docs/vendors/<vendor>.md` before opening the Stage 1 PR. For Stage 2 and Stage 3, keep capability flags `false` until live bench proof with **two read-backs** confirms the exact state on real hardware.

### SSH checks before driver development and deployment

1. Capture the host key without credentials. Verify it independently and obtain operator approval for the exact address, port, transport and key.
2. Test refusal with a changed key on loopback. Assert zero login attempts and no fallback to a different endpoint.
3. Run two fresh pinned sessions. Compare the model, stable identity and running version. Record the platform, role, reader revision and result. Keep device identifiers private.
4. Scope each result to the model and release tested. Keep virtual and physical evidence separate. See the [MikroTik lab procedure](mikrotik-lab-setup.md).

### TLS checks before driver development and deployment

For every TLS vendor, inspect live hardware on **both current stable and target
firmware** before you write or deploy a driver for a new vendor or firmware
version. Follow the [hardware SOP](dev-hardware-validation.md).

1. Set `endpoint` to the lab device's `host:port`. Inspect the leaf, then compare
   the OpenSSL default with the `rustls` RSA preference order. Run these commands
   for TLS 1.2. Repeat with `-tls1_3` for TLS 1.3. Record any unsupported protocol.

   ```sh
   openssl s_client -connect "$endpoint" -tls1_2 </dev/null |
     openssl x509 -noout -text -sha256 -fingerprint
   openssl s_client -connect "$endpoint" -tls1_2 </dev/null 2>&1 |
     grep -E 'Peer (signing digest|signature type)'
   openssl s_client -connect "$endpoint" -tls1_2 \
     -sigalgs rsa_pss_rsae_sha512:rsa_pss_rsae_sha384:rsa_pss_rsae_sha256:rsa_pkcs1_sha256 </dev/null 2>&1 |
     grep -E 'Peer (signing digest|signature type)'
   ```

2. Record the leaf's X.509 version, key type and size, extensions and SHA-256
   fingerprint. Compare fingerprints on the same device to detect rotation.
3. For each client order, record the scheme from `Peer signature type` and the
   signing digest. The certificate's `Signature Algorithm` describes the
   certificate signature only.
4. Unit-test the observed certificates, handshake schemes and pin changes
   before deployment to dev or production. For example, [Tachyon](vendors/tachyon.md#tls-certificates-and-handshake-signatures)
   radios on `1.15.1.55177` negotiate RSA-PSS SHA-256 with default OpenSSL
   and RSA-PSS SHA-384 with `rustls`. The RSA-1024 key cannot fit TLS RSA-PSS
   SHA-512. The `TNS-100` switch uses PKCS#1 v1.5 with SHA-256.

## 7. Anti-Reinvention Checks (`scripts/lint_vendors.py`)

`python3 scripts/lint_vendors.py` (also run by `python3 scripts/lint_manager.py --all`) enforces:

| Check tag | What it prevents |
| --- | --- |
| `[vendor-registry]`, `[vendor-registry-duplicate]` | Missing or duplicate vendor/model entries in `registry.rs`. |
| `[vendor-poll-sql]` | Drift between `registry.rs` and `queue/poll.rs`. |
| `[vendor-backup]` | Drift between `supports_backup` and `snapshots/backup.rs`. |
| `[vendor-scrub-native]` | Missing `_manager_vendor` scrub allowance in `snapshots/scrub.rs`. |
| `[vendor-snmp-location]` | Drift between `supports_snmp_location` and `extract_snmp_location()`. |
| `[vendor-polling]` | Missing dispatch in `polling/vendors.rs`. |
| `[vendor-cpe-onboarding]` | Drift between radio-capable vendors and `polling/cpe_onboarding.rs::KNOWN_VENDORS`. |
| `[vendor-ui-label]` | Missing `VENDOR_LABEL` entry in `web/src/lib/api.js`. |
| `[vendor-stray-model-array]` | Hardcoded model arrays copied outside `registry.rs` / `standards/capability/`. |
| `[vendor-dir-layout]` | Extra top-level directories under `rust/src/devices/` outside `SUPPORTED_VENDORS`. |
| `[vendor-tls-bypass]` | Custom `reqwest::Client::builder`, `danger_accept_invalid_*`, or `ServerCertVerifier` inside `rust/src/devices/`. |
| `[vendor-driver-boundary]` | Direct `sqlx::query`, `SqlitePool`, or `armed_grants` inside `rust/src/devices/`. |
| `[vendor-custom-contract]` | New vendor-specific `*ReadOutcome`, `*ReadError`, or `*PollError` enums. |
| `[vendor-skill]`, `[vendor-onboarding-doc]` | Missing skill sections or onboarding guide/template files. |
