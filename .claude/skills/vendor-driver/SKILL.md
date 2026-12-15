---
name: vendor-driver
description: How to add a model or brand-new vendor (Tachyon, Cambium ePMP, Ubiquiti Wave, MikroTik RouterOS, or future vendors) to SixtyOps Manager 2.0. Use this skill whenever a PR touches rust/src/devices/, the vendor/model registry (rust/src/devices/registry.rs), polling/vendors.rs, polling/cpe_onboarding.rs, snapshot scrubbing or backup selection, or vendor identity parsing. It is the one path for Track A (new model, one PR) and Track B (new vendor, three safe stages). Never invent a second model list or a per-vendor transport/error stack outside the shared contracts.
---

# SixtyOps Manager Vendor Drivers

**BLUF:** One registry owns every supported vendor and model (`rust/src/devices/registry.rs`). Register there first, parse identity in the vendor reader, and keep unproven writes and firmware fail-closed until live dev-hardware bench proof with two read-backs. A new vendor ships in three safe stages — discovery and backup first, config writes second, firmware third. No stage may skip the hardware YubiKey arming, Global Stop, or read-back gates.

**Do not duplicate model lists.** The poll SQL (`rust/src/queue/poll.rs`), the backup vendor query (`rust/src/snapshots/backup.rs`), the SNMP location extractor (`rust/src/snapshots/scrub.rs`), and the Tachyon write gate must agree with the registry. `scripts/lint_vendors.py` enforces that agreement in under 0.5s; the Rust conformance tests in `registry.rs` enforce it again at `cargo test` time. If the gate fails, fix the registry or the missing site — never weaken the gate.

## Authority & Peer References

- Onboarding guide & touchpoint matrix: [`docs/vendor-onboarding.md`](../../../docs/vendor-onboarding.md)
- Per-vendor protocol sheets & template: [`docs/vendors/_template.md`](../../../docs/vendors/_template.md) (`tachyon.md`, `cambium.md`, `ubiquiti.md`, `mikrotik.md`)
- Live dev-host validation: [`docs/dev-hardware-validation.md`](../../../docs/dev-hardware-validation.md)
- Single source of truth: [`rust/src/devices/registry.rs`](../../../rust/src/devices/registry.rs) (`SUPPORTED_VENDORS`, `SUPPORTED_MODELS`, `ModelSpec`)
- Mechanical gate: [`scripts/lint_vendors.py`](../../../scripts/lint_vendors.py), run standalone and hooked into `scripts/lint_manager.py` (including under `--all`)
- Reader & transport contracts: [`rust/src/devices/read_contract/mod.rs`](../../../rust/src/devices/read_contract/mod.rs) (`Target`, `ExpectedIdentity`, `ReadOutcome`, `ReadError`), [`tls.rs`](../../../rust/src/devices/read_contract/tls.rs), [`ssh.rs`](../../../rust/src/devices/read_contract/ssh.rs)
- Existing drivers: `rust/src/devices/tachyon/`, `rust/src/devices/cambium/`, `rust/src/devices/ubiquiti/` (+ legacy `wave/`), `rust/src/devices/mikrotik/`
- Safety contract: [`docs/north-star.md`](../../../docs/north-star.md) — physical human arming, Global Stop, fail-closed holds
- This skill: `.claude/skills/vendor-driver/SKILL.md`; operator-console rules live in `.claude/skills/manager-ui/SKILL.md`

## The Registry Contract

- `SUPPORTED_VENDORS` lists each vendor key once, lowercase: `tachyon`, `cambium`, `ubiquiti`, `mikrotik`.
- `SUPPORTED_MODELS` lists each `(vendor, model)` pair once with its proven roles (`supports_ap`, `supports_cpe`, `supports_router` — migrating to `ModelSpec.roles` in `#1508`) and capabilities (`supports_backup`, `supports_snmp_location`, `supports_config_write`, `supports_firmware`).
- Capability flags are claims of bench proof, not intentions. Set a flag only after the proof named below exists for that exact model. Partial-capability vendors (such as poll-only routers with `supports_backup: false` and `supports_snmp_location: false`) stay out of backup queries, scrubbers, and radio onboarding.
- Model and vendor matching is case-insensitive (`eq_ignore_ascii_case`) everywhere. Keep the canonical casing from the device in the registry (for example `ePMP 4600`, `Wave-AP-Micro`, `CHR`).

## Track A — Adding a New Model to an Existing Vendor (1 PR)

Ship one new model on an existing vendor in a single PR:

1. **Redacted fixtures first.** Add captured, redacted device payloads under `tests/fixtures/<vendor>/<model>/` (or alongside existing driver test fixtures under `rust/src/devices/<vendor>/`, matching the sibling drivers). Scrub every secret before commit — no passwords, community strings, keys, or serials the operator has not approved for fixtures. The fixtures must cover identity, role (AP and CPE when the model supports both), and the config export shape.
2. **Register the model.** Add one `ModelSpec` entry to `SUPPORTED_MODELS` in `rust/src/devices/registry.rs`. Set `supports_backup` and `supports_snmp_location` only when the existing vendor paths already read them from the new model's export; verify per step 5. Leave `supports_config_write` and `supports_firmware` `false` unless bench proof already exists for this exact model.
3. **Parse identity in the reader.** Update SKU/model parsing in `rust/src/devices/<vendor>/read.rs` (for example the Cambium SKU map) so the new model resolves to the canonical registry name and the correct role. Unknown SKUs must keep failing closed with `IdentityMismatch`, never guess.
4. **Keep unproven capabilities fail-closed.** Until live dev-hardware bench proof exists, the model stays `Unknown` / held for config writes and firmware: no entry in the standards capability profiles (`rust/src/standards/capability/`), no write-gate allowance, no firmware driver path. Bench proof means a write or upgrade on the real model followed by two read-backs that confirm the exact state. Record the proof result; only then flip the registry flag in the same or a follow-up PR.
5. **Wire the poll SQL.** The same PR must add the model to the vendor `IN (...)` list in `rust/src/queue/poll.rs::tachyon_poll_sql!`. `scripts/lint_vendors.py` and the registry conformance tests fail until registry and SQL agree in both directions.
6. **Prove with the gate.** Run the mandatory verification checklist below. A Track A PR is done only when the registry tests, `lint_vendors.py`, and `lint_manager.py --all` all pass and the fixture tests cover the new model's identity and role.

## Track B — Adding a Brand-New Vendor (3 Safe Stages)

Ship a new vendor in three stages. Do not combine stages in one PR, and do not start a later stage until the earlier stage's proof exists.

### Stage 1 (Read-Only, Discovery & Backup)

- **Zero-credential TLS pin capture.** First contact performs only the TLS handshake and returns `TrustPending` with the presented fingerprint. It never sends credentials before the operator approves the pin. Reuse the existing pin-verifier pattern from the Tachyon/Ubiquiti readers.
- **Identity and peer reader.** Implement a read-only reader under `rust/src/devices/<vendor>/read.rs` against the `read_contract`: strict expected-identity checks for known devices, auto-discovery probing for `unknown` devices, role detection, firmware, serial, and interface MACs. Fail closed on any mismatch.
- **Config export and secret scrubber proof.** Add the config export path plus a scrubber in `rust/src/snapshots/scrub.rs` that redacts every secret field before storage. Prove it with a test on a fixture that contains live-looking secrets and asserts none survive scrubbing.
- **SNMP `sysLocation` extractor.** Add the vendor's location paths to `extract_snmp_location` so site sync works from the first backup. Unknown shapes return `None`, never a guessed site.
- **Auto-discovery hook.** Register the vendor in `rust/src/polling/vendors.rs`: the known-vendor match arm and the `unknown` discovery probe chain, with the same `TrustPending` and `CertificateChanged` behavior as the existing vendors.
- **Registry and backup selection.** Add the vendor to `SUPPORTED_VENDORS`, its models to `SUPPORTED_MODELS` (backup and SNMP true; write and firmware false), the `vendor IN (...)` backup query in `rust/src/snapshots/backup.rs`, and the poll SQL in `rust/src/queue/poll.rs`.
- **Fake loopback device.** Add a fake device under `acceptance/fakes/` so CI exercises discovery, pin capture, and backup against loopback without hardware.

### Stage 2 (Safe Baseline Config Writes)

- Implement writes **strictly through Manager's single write executor** — no vendor-direct write path, no second executor.
- Every fleet-mutating write requires Hardware YubiKey Arming bound to the exact plan and window, Global Stop enforcement, and one active write per site.
- Read back after every write and roll back on mismatch (`ReadError` fail-closed, never retry blind). Prove the write on the bench with two read-backs before any capability flag flips.
- Add the vendor's capability profiles only for proven fields; everything else stays `Unknown` and held. Flip `supports_config_write` in the registry only after that proof.

### Stage 3 (Firmware Rollout Driver)

- Validate artifacts (model match, version ordering, bank state) before any device is touched.
- Roll out in fleet order: CPEs first, then APs, then switches per site. Keep canary/soak strictly serial and post-soak waves bounded, per `AGENTS.md`.
- Pace reconnects after each reboot and read back identity and firmware after upgrade; a failure stops the queue.
- Require live bench proof on the exact head before merge. Flip `supports_firmware` in the registry only after that proof.

## Frictionless Human Setup

Every new vendor and every new model MUST work from the three-field **Add radio** flow: IP address, username, password. Zero vendor-specific UI fields — no vendor picker, no model field, no port or protocol form.

- Manager discovers vendor, model, role, firmware, serial, connected CPEs, and Site from SNMP `sysLocation` after the one-click TLS pin approval.
- The poll SQL accepts the placeholder `unknown`/`unknown` device so first contact can enter the discovery path; the discovery readers then fill in the real vendor and model.
- Reserve human input for the three things Manager cannot discover: the credentials themselves, TLS trust, and fleet policy intent (YubiKey touch). If a vendor needs more input before first contact, the design is wrong — fix the driver, do not add a form field.
- A model that cannot be discovered from the three-field flow does not ship, even if polling by hand-edit would work.

## Mandatory Verification Checklist

Run all of these before requesting review. Deterministic gates own pass/fail — never eyeball them away:

1. `python3 scripts/lint_vendors.py` — run standalone; registry, poll SQL, backup query, scrubber, polling vendors, stray model arrays, and this skill's required sections all agree.
2. `python3 scripts/lint_manager.py --all` — full repo lint, including the vendor gate (`lint_vendors.py` runs in `lint_manager.py` both standalone and under `--all`), plus Rust checks and linter tests.
3. `cargo test --manifest-path rust/Cargo.toml --lib devices::` — registry conformance tests (poll SQL both directions, SNMP extractor acceptance, no duplicates).
4. **Zero-credential TLS handshake test** — first contact with no approved pin returns `TrustPending`, sends no credentials, and verifies nothing.
5. **Secret-scrubbing proof test** — a fixture with secrets scrubs to zero surviving secret values in the stored payload.
6. **SNMP `sysLocation` test** — the extractor returns the trimmed location for the vendor's native and nested shapes, and `None` for missing or blank values.

## Strict Do / Don't Rules

### Do

- Register first, then parse, then prove. Registry entry, poll SQL, scrubber paths, backup query, `cpe_onboarding.rs` (for radios), and `web/src/lib/api.js` `VENDOR_LABEL` land in the same PR as the reader change.
- Fill out `docs/vendors/<vendor>.md` from `docs/vendors/_template.md` before coding Stage 1.
- Keep capability flags honest: `false` until bench proof with two read-backs exists for that exact model.
- Reuse `read_contract` (`Target`, `ExpectedIdentity`, `ReadOutcome`, `ReadError`, `tls`, `ssh`) and the single write executor for every vendor.
- Match vendor and model case-insensitively; store the device's canonical casing in the registry.
- Add redacted fixtures under `rust/src/devices/<vendor>/fixtures/` and a fake loopback device under `acceptance/fakes/` in the same PR as the driver change.

### Don't

- Don't copy a model list into a second file. The only allowed duplicates are the poll SQL `IN (...)` lists (removed in `#1508`) and the standards capability profiles.
- Don't build a custom `reqwest::Client::builder`, `ServerCertVerifier`, or `danger_accept_invalid_*` inside `rust/src/devices/` — reuse `read_contract::tls` or `read_contract::ssh`.
- Don't introduce new vendor-specific `*ReadOutcome`, `*ReadError`, or `*PollError` enums — return `Result<ReadOutcome, ReadError>` directly.
- Don't put SQLite queries or arming checks inside `rust/src/devices/`, and don't split one vendor across two top-level directories under `rust/src/devices/`.
- Don't add vendor-specific fields to the Add radio form. Ever.
- Don't send credentials before TLS/SSH pin approval, and don't weaken `TrustPending` to make discovery easier.
- Don't flip `supports_config_write` or `supports_firmware` on fixture evidence alone — fixtures prove parsing, only hardware proves writes.
- Don't merge a later Track B stage into an earlier stage's PR to save a review round.
