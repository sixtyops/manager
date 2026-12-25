# Repository guide

## Directories

| Path | Purpose |
| --- | --- |
| `rust/src/` | Manager Rust service, embedded console server, MCP server, and public HTTP/WS API |
| `rust/migrations/` | SQLite schema migrations |
| `web/` | SvelteKit operator console embedded into the Rust binary |
| `acceptance/` | Public API, browser, load, and hardware acceptance contracts |
| `scripts/` | Lint, installation, bench, and changelog tools |
| `dev-host/` | Dev-host bench controller and loop scripts |
| `website/` | Static site files ([deployment guide](../website/DEPLOY.md)) |
| `changelog.d/` | Release note fragments ([fragment rules](../changelog.d/README.md)) |
| `docs/v1-dashboard/` | [Archived v1 dashboard renders and graph behavior](v1-dashboard/README.md) |

## Documentation

- [README](../README.md)
- [Deployment](deployment.md) · [MCP server setup](mcp-setup.md) · [Scheduled rollout logic](rollout-logic.md)
- [North Star](north-star.md) · [One right way](one-right-way.md) · [UI principles](ui-principles.md)
- [Disaster recovery design](design/1261-manager-dr.md) · [Agent-supervised wrapper design](design/manager-agent-wrapper.md) · [Trusted memory probe design](design/967-trusted-probe-observation.md)
- [Rust standards](rust-standards.md) · [Vendor onboarding guide](vendor-onboarding.md)
- Vendor sheets: [Tachyon](vendors/tachyon.md) · [Cambium ePMP](vendors/cambium.md) · [Ubiquiti Wave](vendors/ubiquiti.md) · [MikroTik RouterOS](vendors/mikrotik.md) · [Template](vendors/_template.md)
- [Tachyon expected behavior](tachyon-expected-behavior.md) · [MikroTik firmware acceptance plan](mikrotik-firmware.md) · [MikroTik hardware lab](mikrotik-lab-setup.md) · [MikroTik CHR update bench](mikrotik-update-bench.md)
- [Acceptance suite](../acceptance/README.md) · [Hardware acceptance](../acceptance/hardware/README.md) · [Load gate](../acceptance/load/README.md) · [Tachyon test fixtures](../tests/fixtures/tachyon/README.md)
- [Repository hardening](repo-hardening.md) · [Release SOP](release-sop.md) · [Dev hardware validation](dev-hardware-validation.md) · [Bench controller installation](../dev-host/bench-controller/INSTALL.md) · [Peer operations SOP](peer-operations-sop.md) · [AGENTS.md](../AGENTS.md) · [Changelog](../CHANGELOG.md)

## Rust module API references

- [Local authentication](../rust/src/auth/README.md) · [Settings API](../rust/src/auth/settings/README.md)
- [Inventory, discovery, trust pinning, and `/ws`](../rust/src/inventory/README.md)
- [Config snapshot history and backups](../rust/src/snapshots/README.md)
- [Standards and AP groups API](../rust/src/standards/README.md) · [Capability policy](../rust/src/standards/capability/README.md) · [Drift policy](../rust/src/standards/drift/README.md) · [Association presets](../rust/src/standards/presets/README.md)
- [Configuration preview, approval, and run API](../rust/src/config_preview/README.md)
- [Configuration admission and Global Stop](../rust/src/admission/README.md) · [Configuration executor](../rust/src/executor/README.md)
- [Firmware artifacts and readback API](../rust/src/firmware/README.md)
- [Recovery setup, rotation, validation, and restore API](../rust/src/recovery/README.md)
