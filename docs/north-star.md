# SixtyOps Manager — North Star

> **Status:** v3, decided 2026-12-11. Supersedes v2 (Tachyon-only firmware core).
> **Active epic:** [#1068](https://github.com/sixtyops/manager/issues/1068) (Manager 2.0 Rust foundation, multi-vendor firmware, config compliance, hardware arming, and v1-aligned UI).
> **Historical v1 context:** [rearchitecture.md](rearchitecture.md) and [rollout-logic.md](rollout-logic.md) record the shipped Python v1 serial firmware queue.

---

## Vision

**Keep WISP firmware current and configs compliant across a multi-vendor fleet—safely, with high uptime, and with physical human proof before production changes run.**

SixtyOps Manager lets a small WISP operations team—and the AI agents assisting them—keep a multi-vendor wireless fleet on approved firmware and standard configuration without weekend maintenance marathons, silent config drift, or unguarded automated outages.

## Mission

**Replace manual, error-prone radio maintenance with one lean, self-hosted control plane** that backs up every radio, detects config drift, previews blast radius, requires physical hardware YubiKey arming before fleet mutations activate, rolls changes out safely, halts on the first sign of trouble, and gets out of the operator's way.

## Core Product Pillars

1. **Safe multi-vendor firmware automation.** Serial rollouts in CPE → AP → switch order, one device write and recovery sequence at a time, with pre-update config snapshots, authenticated post-reboot verification, and automatic halt on the first failed check.
2. **Staged config compliance.** Seven-level scoped standards (`global → vendor → model → site → ap_group → ap → cpe`), drift detection, blast-radius preview, impact classification (`Safe`, `Brief CPE drop`, `Can break CPE link`, `Unknown`), canary stages, and health-gated rollback.
3. **Hardware YubiKey arming of work (Target — mandatory for v2 fleet writes).** Agents and operators can inspect inventory, detect drift, preview blast radius, stage plans, and monitor execution—but **arming production work requires physical human proof via a FIDO2/WebAuthn hardware key (YubiKey touch + user verification)** cryptographically bound to the exact plan, target set, and maintenance window. An agent can operate and oversee Manager, but can never self-arm production writes.
4. **Familiar, v1-aligned operator UI (Target for v2).** The Python v1 UI ([UI_STYLE_GUIDE.md](../UI_STYLE_GUIDE.md) and `monitor.html`) is clear and functional. Manager 2.0 stays close to that operator layout—fleet table, signal health, firmware tab, auto-update schedule/status, config compliance, and device drawer—instead of reinventing the UI from scratch.

## Supported Scope & Scale

- **First-wave vendors:** Tachyon Networks, Cambium ePMP, and Ubiquiti Wave. Add new vendors only after existing vendors work end-to-end on real hardware.
- **Standalone by default:** Manager runs on one Linux server using its own database and direct device APIs. External systems (OpenBao, NetBox, Oxidized, Signal, Slack) are optional integrations, never hard requirements.
- **Scale target:** 2,000 devices on one lean server (≤2 average CPU cores, ≤2 GiB RAM, <90s p95 health poll interval), with a clean path to 10,000 devices.
- **Explicit non-targets:** Subscriber billing, full NOC monitoring/alerting platforms, pure wired enterprise networks, and hyperscale ISPs (>50k devices).

---

## Operating Principles

1. **Safety over speed.** A rollout that halts on the first failure is a feature, not a bug. Safety gates have no off switch.
2. **Physical human arming, agent-assisted operation.** Agents prepare, validate, and supervise; a human with a hardware YubiKey arms fleet-mutating work.
3. **Thin vertical slices—no long tails.** Build one real end-to-end slice on real hardware before adding the next policy module. Do not accumulate unwired `dead_code` islands, `#[cfg(test)]`-only vendor drivers, or empty `&[]` proof tables.
4. **Separate protocol proof from release approval.** Bench evidence proves a vendor/family *update or apply mechanic* (for example, Tachyon single-bank flash, ePMP 5.11+ upload+trigger, or Wave v1.0 upgrade API). Runtime operator approval plus YubiKey arming, Firmware Hold, ramp windows, and halt-on-first-failure govern each individual firmware release—without requiring a code change for every version pair.
5. **Deterministic lint before agentic review.** Enforce architecture invariants, anti-bloat rules, safety rules, and PR prompt contracts in fast deterministic linters (`scripts/lint_manager.py`, `cargo clippy`, `cargo deny`). Use reviews for design and safety judgment, not style churn.
6. **Stay close to the v1 UI.** Reuse the v1 information architecture, tokens, and workflows so operators do not relearn the product during the v2 cutover.
7. **Always distinguish shipped from target.** Documentation and UI must state clearly what runs in production today versus what is planned or behind a gate.
8. **Frictionless setup, reserved human attention.** Never ask a human operator to enter information Manager can discover from a radio, browser, or OS. Adding a radio takes only IP, username, and password; Manager auto-discovers vendor, model, role, firmware, serial, connected CPEs, and Site (from SNMP `sysLocation` after one-click TLS certificate pin). Non-default configs on new devices are hints for agent prompts to suggest Manager's off-box syslog IP and draft baseline standards for human approval. Human attention is reserved for physical authority (YubiKey touch), trust decisions (TLS pin), and fleet policy intent. Automatic CPE onboarding applies whenever a trusted AP reports associated peers: Manager pins the reported CPE certificate on first contact, attempts its first read with the parent AP credentials, and fails closed on any later certificate change. Tachyon APs report peers today; additional vendors inherit the same path as their peer reporting is added.

---

## Always-On Safety Defaults

Operators choose *when* and *how fast* within safe bounds; Manager owns *how safe*. Safety gates cannot be disabled, and a halted window cannot be reopened in the same maintenance window.

- **Hardware YubiKey arming (Target — v2 gate):** Fleet firmware rollouts, config compliance enforcement, and high-risk device writes require a fresh FIDO2/WebAuthn hardware touch bound to the previewed plan digest and window.
- **Firmware Hold:** Wait for the configured release-date hold period per model family unless a clean smoke test passes first.
- **Weather Guard & NTP drift block:** Block scheduled admission when outdoor temperature is below threshold or system clock drift is detected.
- **Pre-update config snapshot:** Capture and verify a fresh encrypted config snapshot before every firmware or config write. A failed snapshot stops new writes for the window.
- **Intent-before-dispatch & readback recovery:** Persist write intent before touching any radio. After a lost reply, timeout, or process restart, read back fresh authenticated device state before any retry. Never blindly re-flash or double-reboot.
- **Serial queue & topology order:** Update CPEs, then APs, then switches, one active write and recovery sequence at a time. Never update a parent while required child recovery is incomplete or topology is stale.
- **Post-update verification & smoke checks:** Verify fresh authenticated running version, CPE re-association/peer return, and signal/RSSI health.
- **Halt on first failure:** Any failed gate or device check stops new writes for the entire window and requires operator resolution before the next window resumes (checking the failed device first).
- **Global Stop:** Durable emergency stop that blocks all new write permits across restarts without aborting an in-flight flash mid-write.

---

## Shipped vs Target Status

| Capability | Shipped today (v1 Python) | Current state (v2 Rust) | Target (v2.0 GA) |
|---|---|---|---|
| **Tachyon polling & backup** | Shipped | Wired & passing acceptance/load | Wired with full health/RSSI telemetry |
| **Tachyon firmware rollout** | Shipped (serial queue, single-bank, ramp, cutoff, halt) | Upload/approve/eligibility API only; rollout worker & flash driver unwired | End-to-end wired serial rollout proved on real Tachyon hardware |
| **Cambium ePMP & Ubiquiti Wave** | Not supported | Test-only read/decision modules; not wired into poller or firmware runner | Wired polling, config backup, read-only drift, then bench-proved firmware & safe config writes |
| **Config compliance** | Read-only snapshots / manual push | Scoped standards & preview APIs wired; worker/executor unwired; NTP-only write driver | Wired drift → preview → YubiKey-armed apply → readback for baseline safe fields (`ntp`, `syslog`, `snmp`) and staged link-risk jobs |
| **Hardware YubiKey arming** | Not shipped | Not shipped | Mandatory FIDO2/WebAuthn hardware touch bound to plan + window before fleet writes arm |
| **Operator UI** | Shipped (`monitor.html` + `static/`) | Login/logout shell only | v1-aligned web UI backed 100% by the public API |
| **Disaster recovery** | Local `./data` backup | Local encrypted export/restore | Off-host encrypted DR bundle + offline key recovery ([1261-manager-dr.md](design/1261-manager-dr.md)) |

---

## Delivery Order (Vertical Slices)

Do not start a later stage until the current vertical slice works end-to-end on real hardware with zero new `dead_code` debt:

1. **Slice 1 — Foundation & Guardrails:** North Star v3, README, workflow alignment, PR prompt contract, and opinionated deterministic linter with shrink-only debt ratchet.
2. **Slice 2 — End-to-End Tachyon Firmware (v2 Rust):** Wire real Tachyon firmware staging, activation, reboot, fresh verification, RSSI/peer smoke check, pre-update snapshot, and serial rollout worker on real lab hardware—retiring the unwired `firmware/` dead-code debt.
3. **Slice 3 — Hardware YubiKey Arming:** Implement FIDO2/WebAuthn hardware key registration and cryptographic plan/window arming in Rust, enforced at the common write executor so neither humans nor agents can activate fleet writes without physical proof.
4. **Slice 4 — End-to-End Config Compliance (Tachyon):** Wire `config_jobs/worker` to a real `StageExecutor` with real multi-field Tachyon config apply (`ntp`, `syslog`, `snmp`) and post-apply readback, closing the standards → drift → preview → YubiKey arm → apply loop.
5. **Slice 5 — Multi-Vendor Live Wiring (Cambium ePMP & Ubiquiti Wave):** Promote ePMP and Wave out of test-only modules into the live poller and backup pipeline first (inventory + encrypted backups + read-only drift), then add bench-verified firmware and safe config apply per vendor.
6. **Slice 6 — v1-Aligned UI & Cutover:** Port the familiar v1 operator UI to the v2 API (fleet table, signal health, firmware, auto-update, compliance, device drawer, YubiKey arming prompt), complete DR bundles and 2,000-device load proof, and cut over from Python v1 to Rust v2.0.
