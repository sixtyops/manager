# Repository guide

## Top-level directories

| Path | Purpose |
| --- | --- |
| `rust/src/` | Manager Rust service, embedded console server, MCP server, and public HTTP/WS API |
| `rust/migrations/` | SQLite schema migrations |
| `web/` | SvelteKit operator console embedded into the Rust binary |
| `acceptance/` | Black-box HTTP/WS, browser, load, and hardware acceptance contracts |
| `scripts/` | Deterministic linters (`lint_manager.py`, `lint_vendors.py`, `lint_ui.py`), installer, bench helpers, and changelog tooling |
| `dev-host/` | Authorized dev-host bench controller and loop scripts |
| `website/` | Static public site for `sixtyops.net` ([deployment guide](../website/DEPLOY.md)) |
| `changelog.d/` | Pending release note fragments ([fragment rules](../changelog.d/README.md)) |
| `docs/v1-dashboard/` | [Archived v1 dashboard renders and graph behavior](v1-dashboard/README.md) |

## Operator and product documentation

- [README](../README.md) — product overview, supported vendor/model matrix, and local development
- [Deployment](deployment.md) — Docker Compose install, runtime environment variables, and HTTPS reverse-proxy controls
- [MCP server setup](mcp-setup.md) — read-only/planning stdio MCP server (`sixtyops-manager mcp`), tools, and prompts
- [North Star](north-star.md) — Manager v3 product vision, safety defaults, and vertical-slice delivery order
- [Scheduled rollout logic](rollout-logic.md) — maintenance windows, Firmware Hold, ramp concurrency, cutoffs, and failure holds
- [UI principles](ui-principles.md) — SvelteKit operator console design system and WCAG 2.2 AA rules
- [Disaster recovery design](design/1261-manager-dr.md) — off-host backup bundle, escrow, and clean-host restore design
- [Agent-supervised wrapper design](design/manager-agent-wrapper.md) — optional MCP watcher architecture and bounded same-window resume contract
- [One right way (legacy v1 contract)](one-right-way.md) — historical v1 Tachyon safety contract
- [Changelog](../CHANGELOG.md) — versioned release history

## Engineering, vendor drivers, and test suites

- [Local offline developer tutorial](local-tutorial.md) — build, run on loopback with an isolated workspace, and run offline checks with no live devices
- [Rust standards](rust-standards.md) — crate layout, error handling, async cancellation, safety, and CI Cargo gates
- [Vendor onboarding guide](vendor-onboarding.md) — model/vendor status matrix, touchpoints, and `lint_vendors.py` rules
- Vendor protocol sheets: [Tachyon](vendors/tachyon.md) · [Cambium ePMP](vendors/cambium.md) · [Ubiquiti Wave](vendors/ubiquiti.md) · [MikroTik RouterOS](vendors/mikrotik.md) · [Template](vendors/_template.md)
- [Tachyon expected behavior](tachyon-expected-behavior.md) — observed AP/CPE recovery signals and dual-address behavior
- [MikroTik firmware acceptance plan](mikrotik-firmware.md) · [MikroTik hardware lab](mikrotik-lab-setup.md) · [MikroTik CHR update bench](mikrotik-update-bench.md)
- Acceptance and fixture docs: [Acceptance suite](../acceptance/README.md) · [Hardware acceptance](../acceptance/hardware/README.md) · [Load gate](../acceptance/load/README.md) · [Tachyon test fixtures](../tests/fixtures/tachyon/README.md)

## Rust module API references

- [Local authentication](../rust/src/auth/README.md) · [Settings API](../rust/src/auth/settings/README.md)
- [Inventory, discovery, trust pinning, and `/ws`](../rust/src/inventory/README.md)
- [Config snapshot history and backups](../rust/src/snapshots/README.md)
- [Standards and AP groups API](../rust/src/standards/README.md) · [Capability policy](../rust/src/standards/capability/README.md) · [Drift policy](../rust/src/standards/drift/README.md) · [Association presets](../rust/src/standards/presets/README.md)
- [Configuration preview, approval, and run API](../rust/src/config_preview/README.md)
- [Configuration admission and Global Stop](../rust/src/admission/README.md) · [Configuration executor](../rust/src/executor/README.md)
- [Firmware artifacts and readback API](../rust/src/firmware/README.md)
- [Recovery setup, rotation, validation, and restore API](../rust/src/recovery/README.md)

## Maintainer and lab operations

- [Repository hardening](repo-hardening.md) — GitHub branch/tag rulesets and signed-tag CI gate
- [Release SOP](release-sop.md) — changelog collection, signed tagging, provenance, and release dispatch
- [Dev hardware validation](dev-hardware-validation.md) — authorized lab access, lock reservation, and bench procedures
- [Bench controller installation](../dev-host/bench-controller/INSTALL.md) · [Trusted memory probe design](design/967-trusted-probe-observation.md)
- [Peer operations SOP](peer-operations-sop.md) · [Agent rules (`AGENTS.md`)](../AGENTS.md)
