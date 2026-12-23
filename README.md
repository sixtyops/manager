# SixtyOps Manager

SixtyOps Manager keeps WISP firmware current and checks configuration compliance across a multi-vendor fleet. The Rust service embeds the SvelteKit operator console at `/` and requires physical FIDO2/WebAuthn hardware-key arming before fleet writes run.

> **Status & license:** Pre-production software, source-available under the [Elastic License 2.0](LICENSE) with no warranty. Test on dedicated lab devices first.

## Supported vendors and models

Capabilities below match [`rust/src/devices/registry.rs`](rust/src/devices/registry.rs) on `main`. Each firmware release still requires operator approval and hardware-key arming.

| Vendor | Models | Roles | Poll & Peers | Encrypted Backup & SNMP Site | Config Write | Firmware Update |
| --- | --- | --- | --- | --- | --- | --- |
| Tachyon | `TNA-301`, `TNA-303X`, `TNA-303L-65` | AP, CPE | Yes | Yes | Yes | Yes (lab-verified) |
| Tachyon | `TNA-303L-65-LIB`, `TNA-305A`, `TNA-305X` | AP, CPE | Yes | Yes | No | No |
| Tachyon | `TNS-100` | Switch | Poll only | Yes | No | No |
| Cambium | `ePMP AC` | AP, CPE | Yes | Yes | No | Yes (lab-verified) |
| Cambium | `ePMP AX` | AP, CPE | Yes | Yes | No | No |
| Ubiquiti | `Wave-AP-Micro` | AP, CPE | Yes | Yes | No | Yes (lab-verified) |
| Ubiquiti | `Wave-Nano`, `Wave-AP` | AP, CPE | Yes | Yes | No | No |
| MikroTik | `CHR`, `E60iUGS` (hEX S) | Router | Poll & neighbors (pinned SSH) | No | No | No |

## Documentation

- **Operators:** [Deployment](docs/deployment.md) · [MCP server setup](docs/mcp-setup.md) · [Scheduled rollout logic](docs/rollout-logic.md) · [Disaster recovery design](docs/design/1261-manager-dr.md)
- **Product & architecture:** [North Star](docs/north-star.md) · [Repository & API guide](docs/repository-guide.md) · [UI principles](docs/ui-principles.md) · [Archived v1 dashboard](docs/v1-dashboard/README.md)
- **Contributors & drivers:** [Local developer tutorial](docs/local-tutorial.md) · [Vendor onboarding](docs/vendor-onboarding.md) · [Rust standards](docs/rust-standards.md) · [Acceptance suite](acceptance/README.md) · [Changelog](CHANGELOG.md)

## Local development

Prerequisites: Rust toolchain pinned in [`rust/rust-toolchain.toml`](rust/rust-toolchain.toml) (`1.100.1`), Node.js 24, and Python 3.12 or newer (for linters and acceptance tests).

Build the SvelteKit console before starting the Rust service. From the repository root:

```sh
(cd web && npm ci --ignore-scripts && npm run build)
cd rust
export CARGO_TARGET_DIR="$HOME/.cache/manager/cargo-target/$(rustup show active-toolchain | cut -d' ' -f1)"
MANAGER_ALLOW_GENERIC_ADMIN_SETUP=1 cargo run --locked --bin sixtyops-manager
```

`MANAGER_ALLOW_GENERIC_ADMIN_SETUP=1` is for local development only; production installs reject generic usernames such as `admin` and require a named human administrator account.

Open `http://127.0.0.1:8000/`. Run `python3 scripts/lint_manager.py`, `python -m pytest -v`, and the [acceptance suite](acceptance/README.md) to verify changes.

## Support and license

- Questions and bug reports: [GitHub Issues](https://github.com/sixtyops/manager/issues)
- License: [Elastic License 2.0 (ELv2)](LICENSE)
