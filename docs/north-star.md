# SixtyOps Manager — North Star

> **Status:** v3, decided 2026-12-11; updated 2026-12-18 under [#1646](https://github.com/sixtyops/manager/issues/1646) with the optional agent-supervised wrapper architecture ([design note](design/manager-agent-wrapper.md)). Supersedes v2 (Tachyon-only firmware core).
> **Active epic:** [#1068](https://github.com/sixtyops/manager/issues/1068) (Manager 2.0 Rust foundation, multi-vendor firmware, config compliance, hardware arming, and SvelteKit console).

---

## Vision

**Keep WISP firmware current and configs compliant across a multi-vendor fleet—safely, with high uptime, and with physical human proof before production changes run.**

SixtyOps Manager lets a small WISP operations team—and the AI agents assisting them—keep a multi-vendor wireless fleet on approved firmware and standard configuration without weekend maintenance marathons, silent config drift, or unguarded automated outages.

## Mission

**Replace manual, error-prone radio maintenance with one lean, self-hosted control plane** that backs up every radio, detects config drift, previews blast radius, requires physical hardware YubiKey arming before fleet mutations activate, rolls changes out safely, halts on the first sign of trouble, and gets out of the operator's way.

## Core Product Pillars

1. **Safe multi-vendor firmware automation.** Rollouts in CPE → AP → switch order per site (strictly serial during canary/soak `ramp_ordinal == 1`; post-soak `ramp_ordinal >= 2` permits explicit bounded cross-site waves `max_concurrent` in `1..=16`, default `1`, with at most one active write per site), with pre-update config snapshots, authenticated post-reboot verification, and automatic halt on the first failed check.
2. **Staged config compliance.** Seven-level scoped standards (`global → vendor → model → site → ap_group → ap → cpe`), drift detection, blast-radius preview, impact classification (`Safe`, `Brief CPE drop`, `Can break CPE link`, `Unknown`), canary stages, and health-gated rollback.
3. **Hardware YubiKey arming of work (Target — mandatory for v2 fleet writes).** Agents and operators can inspect inventory, detect drift, preview blast radius, stage plans, and monitor execution—but **arming production work requires physical human proof via a FIDO2/WebAuthn hardware key (YubiKey touch + user verification)** cryptographically bound to the exact plan, target set, and maintenance window. An agent can operate and oversee Manager, but can never self-arm production writes.
4. **Operator console.** Keep fleet health, firmware, schedules, config compliance, and arming accessible in SvelteKit.
5. **Optional agent-supervised wrapper (Target — [#1646](https://github.com/sixtyops/manager/issues/1646), [design note](design/manager-agent-wrapper.md)).** Add an optional external wrapper around `sixtyops-manager` without removing any Manager capability. Manager remains the standalone safety core, authoritative alert emitter, live config backup authority, and web arming console. Preserve Manager's config backup pipeline and read APIs (`rust/src/snapshots/`, `/api/configs/{ip}`, `/api/configs/{ip}/latest`, and MCP backup readouts) as the `live = source of truth` contract for Treehouse Ops. The wrapper reads Manager through `sixtyops-manager mcp` with least-privilege credentials. It vets new firmware notices against security/performance release notes and vendor/WISP forums, sends additive Signal alerts, watches maintenance windows, and opens tested PRs for verified non-impacting faults. A missing watcher never gates or delays dispatch.

## Supported Scope & Scale

- **First-wave vendors:** Tachyon Networks, Cambium ePMP, and Ubiquiti Wave. Add new vendors only after existing vendors work end-to-end on real hardware.
- **Standalone by default:** Manager runs on one Linux server using its own database and direct device APIs. External systems (OpenBao, NetBox, Oxidized, Signal, Slack) are optional integrations, never hard requirements.
- **Scale target:** 2,000 devices on one lean server (≤2 average CPU cores, ≤2 GiB RAM, <90s p95 health poll interval), with a clean path to 10,000 devices.
- **Explicit non-targets:** Subscriber billing, full NOC monitoring/alerting platforms, pure wired enterprise networks, and hyperscale ISPs (>50k devices).

---

## Operating Principles

1. **Safety over speed.** A rollout that halts on the first failure is a feature, not a bug. Safety gates have no off switch.
2. **Physical human arming, optional agent supervision.** Optional external wrapper agents vet new releases, send additive Signal alerts, watch maintenance windows, and open tested PRs for verified non-impacting bugs. A human operator owns target pinning, hardware YubiKey arming, full PR review/merge/release deployment, and YubiKey-confirmed bounded resume.
3. **Thin vertical slices—no long tails.** Build one real end-to-end slice on real hardware before adding the next policy module. Do not accumulate unwired `dead_code` islands, `#[cfg(test)]`-only vendor drivers, or empty `&[]` proof tables.
4. **Separate protocol proof from release approval.** Bench evidence proves a vendor/family *update or apply mechanic* (for example, Tachyon single-bank flash, ePMP 5.11+ upload+trigger, or Wave v1.0 upgrade API). Runtime operator approval plus YubiKey arming, Firmware Hold, ramp windows, and halt-on-first-failure govern each individual firmware release—without requiring a code change for every version pair.
5. **Deterministic lint before agentic review.** Enforce architecture invariants, anti-bloat rules, safety rules, and PR prompt contracts in fast deterministic linters (`scripts/lint_manager.py`, `cargo clippy`, `cargo deny`). Use reviews for design and safety judgment, not style churn.
6. **Always distinguish shipped from target.** Documentation and UI must state clearly what runs in production today versus what is planned or behind a gate.
7. **Frictionless setup, reserved human attention.** Never ask a human operator to enter information Manager can discover from a radio, browser, or OS. Adding a radio takes only IP, username, and password; Manager auto-discovers vendor, model, role, firmware, serial, connected CPEs, and Site (from SNMP `sysLocation` after one-click TLS certificate pin). Non-default configs on new devices are hints for agent prompts to suggest Manager's off-box syslog IP and draft baseline standards for human approval. Human attention is reserved for physical authority (YubiKey touch), trust decisions (TLS pin), and fleet policy intent. Automatic CPE onboarding applies whenever a trusted AP reports associated peers: Manager pins the reported CPE certificate on first contact, attempts its first read with the parent AP credentials, and fails closed on any later certificate change. Tachyon APs report peers today; additional vendors inherit the same path as their peer reporting is added.

---

## Always-On Safety Defaults

Operators choose *when* and *how fast* within safe bounds; Manager owns *how safe*. Safety gates cannot be disabled. Under Target Slice W4c ([#1652](https://github.com/sixtyops/manager/issues/1652)), impacting or uncertain failures keep the maintenance window closed, and only verified Class B tooling faults may resume inside the original cutoff under the full [bounded same-window resume contract](design/manager-agent-wrapper.md#bounded-same-window-resume-contract).

- **Hardware YubiKey arming (Target — v2 gate):** Fleet firmware rollouts, config compliance enforcement, and high-risk device writes require a fresh FIDO2/WebAuthn hardware touch bound to the previewed plan digest and window.
- **Firmware Hold:** Wait for the configured release-date hold period per model family unless a clean smoke test passes first.
- **Weather Guard & NTP drift block:** Block scheduled admission when outdoor temperature is below threshold or system clock drift is detected.
- **Pre-update config snapshot:** Capture and verify a fresh encrypted config snapshot before every firmware or config write. A failed snapshot stops new writes for the window.
- **Intent-before-dispatch & readback recovery:** Persist write intent before touching any radio. After a lost reply, timeout, or process restart, read back fresh authenticated device state before any retry. Never blindly re-flash or double-reboot.
- **Serial canary & bounded post-soak topology order:** Update CPEs, then APs, then switches per site. Keep canary/soak (`ramp_ordinal == 1`) strictly serial (one active write and recovery sequence at a time across the rollout); post-soak (`ramp_ordinal >= 2`) permits bounded cross-site waves (`max_concurrent` in `1..=16`, default `1`) with at most one active write per site. Never update a parent while required child recovery is incomplete or topology is stale.
- **Post-update verification & smoke checks:** Verify fresh authenticated running version, CPE re-association/peer return, and signal/RSSI health.
- **Halt on first failure:** Any failed gate or device check stops new writes immediately. **Shipped:** a failed rollout blocks new automatic plans for that window, while `POST /api/firmware/rollouts/{id}/resume` currently accepts non-`cutoff` admin resumes without fault-class checks. **Target (Slice W4c — [#1652](https://github.com/sixtyops/manager/issues/1652)):** narrow `/resume` fail-closed so Class A failures keep the window closed until a later window. Only a verified Class B tooling fault may resume inside the original cutoff, at most once per rollout per window, when all preconditions pass ([bounded same-window resume contract](design/manager-agent-wrapper.md#bounded-same-window-resume-contract)).
- **Global Stop:** Durable emergency stop that blocks all new write permits across restarts without aborting an in-flight flash mid-write.

---

## Delivery Order (Vertical Slices)

Do not start a later stage until the current vertical slice works end-to-end on real hardware with zero new `dead_code` debt:

1. **Slice 1 — Foundation & Guardrails:** North Star v3, README, workflow alignment, PR prompt contract, and opinionated deterministic linter with shrink-only debt ratchet.
2. **Slice 2 — End-to-End Tachyon Firmware (v2 Rust):** Wire real Tachyon firmware staging, activation, reboot, fresh verification, RSSI/peer smoke check, pre-update snapshot, and serial rollout worker on real lab hardware—retiring the unwired `firmware/` dead-code debt.
3. **Slice 3 — Hardware YubiKey Arming:** Implement FIDO2/WebAuthn hardware key registration and cryptographic plan/window arming in Rust, enforced at the common write executor so neither humans nor agents can activate fleet writes without physical proof.
4. **Slice 4 — End-to-End Config Compliance (Tachyon):** Wire `config_jobs/worker` to a real `StageExecutor` with real multi-field Tachyon config apply (`ntp`, `syslog`, `snmp`) and post-apply readback, closing the standards → drift → preview → YubiKey arm → apply loop.
5. **Slice 5 — Multi-Vendor Live Wiring (Cambium ePMP & Ubiquiti Wave):** Promote ePMP and Wave out of test-only modules into the live poller and backup pipeline first (inventory + encrypted backups + read-only drift), then add bench-verified firmware and safe config apply per vendor.
6. **Slice 6 — Operator console and release:** Complete disaster recovery and verify the 2,000-device load target.
7. **Slice 7 — Optional Agent-Supervised Wrapper ([#1646](https://github.com/sixtyops/manager/issues/1646), [design note](design/manager-agent-wrapper.md)):** Add durable firmware-notice feeds and advisory triage readouts (W2), optional external release-intake watcher with Signal alerts (W3), structured halt evidence (W4a), verified late-recovery readback reconciliation (W4b), fail-closed narrowing of `/resume` with Class B checks and fresh YubiKey touch (W4c), optional external maintenance-window watcher (W5), and authorized `sixtyops manager dev` bench validation (W6).
