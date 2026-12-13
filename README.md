# SixtyOps Manager

**Safe firmware updates and config compliance for multi-vendor WISP fleets requiring high uptime.**

SixtyOps Manager is a self-hosted control plane that keeps wireless access points, CPEs, and switches on approved firmware and standard configuration—with automatic safety gates, agent-assisted workflows, and physical hardware key arming before fleet changes run.

See [docs/north-star.md](docs/north-star.md) for the full North Star (v3) and shipped-vs-target roadmap.

---

## Shipped Today vs Manager 2.0 (Rust)

| Area | Shipped today (v1 Python — default service) | Manager 2.0 (Rust — in development under `rust/`) |
|---|---|---|
| **Vendors** | Tachyon Networks (TNA-301/302/303x/303L/303L-65, TNS-100) | Multi-vendor target: Tachyon, Cambium ePMP, Ubiquiti Wave (Tachyon polling/backup wired today) |
| **Firmware automation** | Serial CPE → AP → switch queue, pre-update reboot, ramp windows, cutoff, Firmware Hold, Weather Guard, halt on first failure | Durable intent-before-dispatch state machines, pinned TLS, SHA-256 artifact store (end-to-end rollout wiring in progress) |
| **Config compliance** | Encrypted config backups, diff, manual push/restore | 7-level scoped standards, blast-radius preview, impact classes, staged execution with readback (wiring in progress) |
| **Human arming** | Local login + roles (viewer/operator/admin) | **Target:** Hardware YubiKey (FIDO2/WebAuthn physical touch) arming required before production writes activate, even when overseen by agents |
| **Operator UI** | Full web UI (`updater/templates/monitor.html`) | Target: stays close to the proven v1 layout over the public v2 API |
| **Scale target** | Single-server SQLite | 2,000 devices on one server (≤2 cores, ≤2 GiB RAM), scaling to 10,000 |

---

## How v1 Works Today (Tachyon Firmware Automation)

Scheduled work uses one serial queue. It processes CPEs, then APs, then switches, one device at a time. Auto-Update is the switch for scheduled work. The first used maintenance windows for a new firmware family or artifact use the configured 30–120 minute ramp. A persisted cutoff stops new starts and lets active recovery finish. Any failed check stops the queue; after resume, Manager checks the failed device first. See [docs/gradual-rollout.md](docs/gradual-rollout.md).

![Dashboard — device table with signal health and update status](docs/screenshots/dashboard.png)

![Auto-update configuration — schedule, firmware, and rollout settings](docs/screenshots/auto-update-config.png)

![Config compliance — policy enforcement and backup status](docs/screenshots/config-compliance.png)

### Steps

1. Add APs and switches with credentials — Manager discovers attached CPEs and maps tower sites.
2. Upload firmware files via the **Firmware** tab.
3. Configure the scheduler in the **Auto-Update** tab:
   - Set maintenance windows (days and hours)
   - Assign firmware images to device models
   - Set safety thresholds (temperature, timezone)
4. Enable scheduled updates, or run immediate single-device updates from the device table without affecting the scheduled queue.

### Built-in Safety Mechanisms

- **Serial scheduled queue** — Updates one device at a time in CPE, AP, then switch order.
- **Pre-update reboot & recovery** — Reboots each device and confirms recovery before writing firmware.
- **Temperature & timezone validation** — Blocks scheduled updates below threshold (default −4 °C / 25 °F) or when clock drift risks daytime outages.
- **Firmware Hold** — Holds scheduled work until the family hold clears; manual single-device updates record an explicit bypass.
- **Halt on first failure** — Any failed check stops the queue for the window until an operator reviews and resolves it.
- **Hardware YubiKey arming (v2 target)** — Physical FIDO2 touch bound to the previewed plan and maintenance window before fleet writes activate.

---

## Quick Start

Both options below include a bundled nginx reverse proxy with HTTPS (self-signed out of the box, Let's Encrypt available via setup).

For a step-by-step walkthrough, see [docs/quickstart.md](docs/quickstart.md) and [docs/post-deploy-checklist.md](docs/post-deploy-checklist.md).

### Production Deployment (v1)

```bash
curl -sSL https://raw.githubusercontent.com/sixtyops/manager/main/scripts/install.sh \
  | sudo bash
```

Visit `https://your-server` to set the admin password, configure HTTPS, and back up `./data` and `./firmware` outside the install directory.

### Local Testing

```bash
git clone https://github.com/sixtyops/manager.git
cd manager
./deploy.sh
```

### Behind Your Own Reverse Proxy

```bash
docker compose up -d --build
```

The app listens on port 8000. See [docs/deployment.md](docs/deployment.md) for deployment options.

---

## Documentation

- **[North Star (v3)](docs/north-star.md)** — Multi-vendor firmware, config compliance, hardware YubiKey arming, v1-aligned UI, and vertical-slice roadmap
- **[Quickstart](docs/quickstart.md)** — Install to first device polled
- **[Post-Deploy Checklist](docs/post-deploy-checklist.md)** — 5-minute verification after install
- **[Deployment Guide](docs/deployment.md)** — HTTPS, Compose, and environment variables
- **[Scheduled Firmware Queue](docs/gradual-rollout.md)** — Queue order, ramp, cutoff, and recovery
- **[Rust Standards](docs/rust-standards.md)** — Manager 2.0 Rust engineering and safety rules
- **[API Reference](docs/api.md)** — REST endpoints and WebSocket protocol
- **[MCP Server](docs/mcp-setup.md)** — Read-only stdio MCP tools and fleet config-hinting prompts for operator AI agents
- **[Architecture](docs/architecture.md)** — Current v1 design and data flow
- **[Troubleshooting](docs/troubleshooting.md)** — Top failure modes with symptom → diagnose → recover

---

## For Developers

### Python v1

```bash
uvicorn updater.app:app --reload --port 8000
pytest -v --ignore=tests/integration
```

### Rust v2 & Opinionated Linter

```bash
# Run the deterministic architecture & workflow linter
python3 scripts/lint_manager.py

# Run Rust gates from rust/
cd rust
cargo fmt --all -- --check
cargo clippy --workspace --all-targets --all-features --locked -- \
  -D warnings -D clippy::pedantic -D clippy::unwrap_used -D clippy::expect_used -D clippy::panic
cargo test --workspace --all-features --locked
```

Live hardware validation is documented in [docs/dev-hardware-validation.md](docs/dev-hardware-validation.md).

### Rust 2.0 Development Backups

The Rust service keeps its recovery key in `keys/` beside the default database directory `data/` (override with `key_dir` or `MANAGER_KEY_DIR`, mode `0700`, outside the database directory). Off-host encrypted DR bundles are designed in [docs/design/1261-manager-dr.md](docs/design/1261-manager-dr.md); until they ship, back up `keys/` separately and keep recovery material offline.

### Pull Request Workflow

1. Branch from fetched `origin/main` in an isolated worktree.
2. Build thin, wired vertical slices—do not add new unwired `dead_code` modules or empty proof tables.
3. Run the opinionated linter (`python3 scripts/lint_manager.py`) and test suite before pushing.
4. Set the **PR subject (title)** and **`## Prompt` description** to the exact prompt given to the agent to generate the solution.

---

## License

See [LICENSE](LICENSE).
