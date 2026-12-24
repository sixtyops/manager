# SixtyOps Manager

SixtyOps Manager keeps WISP firmware current and checks configuration compliance across a multi-vendor fleet. The Rust service embeds the SvelteKit operator console at `/`.

- [Deployment](docs/deployment.md)
- [MCP server setup](docs/mcp-setup.md)
- [North Star](docs/north-star.md)
- [Scheduled rollout logic](docs/rollout-logic.md)
- [Repository guide](docs/repository-guide.md)
- [Vendor onboarding](docs/vendor-onboarding.md)
- [Rust standards](docs/rust-standards.md)
- [Archived dashboard and graph behavior](docs/v1-dashboard/README.md)
- [Changelog](CHANGELOG.md)

## Supported vendors and models

Capabilities below match [`rust/src/devices/registry.rs`](rust/src/devices/registry.rs) on `main`.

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

## Local development

Prerequisites: Rust toolchain pinned in [`rust/rust-toolchain.toml`](rust/rust-toolchain.toml) (`1.100.1`), Node.js 24, and Python 3.12 or newer (for linters and acceptance tests).

Build the console before starting the Rust service. From the repository root:

```sh
(cd web && npm ci --ignore-scripts && npm run build)
cd rust
export CARGO_TARGET_DIR="$HOME/.cache/manager/cargo-target/$(rustup show active-toolchain | cut -d' ' -f1)"
MANAGER_ALLOW_GENERIC_ADMIN_SETUP=1 cargo run --locked --bin sixtyops-manager
```

`MANAGER_ALLOW_GENERIC_ADMIN_SETUP=1` enables generic usernames such as `admin` during local development; by default Manager rejects generic usernames (`rust/src/auth/mod.rs`).

Open `http://127.0.0.1:8000/`. Run the [acceptance suite](acceptance/README.md) against the compiled service.
