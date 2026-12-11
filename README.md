# SixtyOps Manager

## Safe scheduled firmware updates

Scheduled work uses one serial queue. It processes CPEs, then APs, then
switches, one device at a time. Auto-Update is the switch for scheduled work.
The first used maintenance windows for a new firmware family or artifact use
the configured 30-120 minute ramp. The cutoff stops new starts and lets active
recovery finish. A failure stops the queue. After resume, Manager checks that
device first. See [the rollout guide](docs/gradual-rollout.md).

Automated firmware updates for Tachyon wireless networks — handles scheduling, gradual rollouts, and safety checks so you don't have to update APs manually.

A firmware cycle means logging into each AP and every attached CPE, uploading the image, selecting the right bank, and waiting for the reboot. One device at a time. In the middle of the night. With hundreds of devices across dozens of sites, it's a lot of work — and it tends to get skipped. SixtyOps handles it automatically: add your APs once with credentials and set a maintenance window; the first windows for new firmware last 30 then 120 minutes by default, followed by normal windows until the queue is empty, and the first failure stops the queue. Setup takes 15 minutes.

![Dashboard — device table with signal health and update status](docs/screenshots/dashboard.png)

![Auto-update configuration — schedule, firmware, and rollout settings](docs/screenshots/auto-update-config.png)

![Config compliance — policy enforcement and backup status](docs/screenshots/config-compliance.png)

## How It Works

1. Add APs and switches (top left) — the system discovers CPEs attached to each AP and assigns devices to tower sites based on the AP's location field
2. Upload firmware files via the **Firmware** tab
3. Configure the scheduler in the **Auto-Update** tab:
   - Set your maintenance window (e.g., Sunday 2–6 AM)
   - Assign firmware images to device models
   - Set safety thresholds (temperature, timezone)
4. Scheduled work uses a serial queue. Manager processes CPEs, then APs, then switches, one device at a time. The first used windows for a new firmware family or artifact use the configured minute ramp. A cutoff stops new starts and lets active recovery finish. A failed check stops the queue. After resume, Manager checks the failed device first.

You can also trigger immediate updates on any single AP, CPE, or switch from the device table's **Update** column without affecting the scheduled rollout.

## Safety Mechanisms

- **Temperature validation** — Blocks scheduled updates if temperature is below the threshold (default −4 °C / 25 °F)
- **Timezone validation** — Prevents daytime updates that would cause outages due to device clock drift
- **Serial scheduled queue** — Updates one device at a time in CPE, AP, then switch order
- **Firmware Hold** — Holds scheduled work until the family hold clears; manual per-device updates can proceed
- **Automatic pause on failure** — Any failed update stops the rollout; manually review and resume from the rollout status panel
- **Maintenance windows** — Updates only run during configured days and times

## Supported Devices

**Tachyon Networks:**
- TNA-301
- TNA-302
- TNA-303x
- TNA-303L
- TNA-303L-65
- TNS-100

## Additional Features

- **Manual updates** — Immediate firmware push on any single AP, CPE, or switch without affecting the scheduled rollout
- **Signal health monitoring** — Real-time signal strength and distance visualization across your fleet
- **Serial updates** — Scheduled work and the update runner process one device at a time
- **Real-time progress** — WebSocket-based live update status during rollouts

## Dangerous / Experimental Features

The following features involve untested or high-impact operations — use with care:

- **Configuration backup and restore** — Device configuration snapshots and CSV import/export

These are marked **DANGEROUS** in the UI and should only be used after testing in a lab environment.

## Quick Start

Both options below include a bundled nginx reverse proxy with automatic HTTPS — self-signed out of the box, with Let's Encrypt available via the setup wizard.

For a step-by-step walkthrough from install to first device polled (about 10 minutes), see [docs/quickstart.md](docs/quickstart.md). After install, run through [docs/post-deploy-checklist.md](docs/post-deploy-checklist.md) — a 5-minute smoke test that confirms notifications, audit logging, backups, HTTPS, and the update channel are wired correctly.

### Production Deployment

```bash
curl -sSL https://raw.githubusercontent.com/sixtyops/manager/main/scripts/install.sh \
  | sudo bash
```

Installs Docker, configures HTTPS, generates credentials, and starts the
system.

Visit `https://your-server` to complete the setup wizard:
1. Change default password
2. Configure Let's Encrypt (optional)
3. Back up `./data` and `./firmware` outside the install directory

### Local Testing

```bash
git clone https://github.com/sixtyops/manager.git
cd manager
./deploy.sh
```

Access at `https://localhost` (accept self-signed certificate).

### Behind Your Own Reverse Proxy

```bash
docker compose up -d --build
```

The app listens on port 8000. The bundled nginx is included but has no published ports — your proxy forwards directly to `localhost:8000`. To expose nginx on custom ports instead (e.g., for the built-in SSL management), add a `docker-compose.override.yml`.

See [docs/deployment.md](docs/deployment.md) for full deployment options.

## Usage

### Scheduled Automatic Updates

1. Add APs and switches with credentials (top left, "Add APs & Switches" card)
2. Upload firmware files (**Firmware** tab)
3. Configure scheduler (**Auto-Update** tab):
   - Set maintenance window (days and time range)
   - Assign firmware to device models
   - Set temperature threshold (default: −4 °C / 25 °F)
4. Enable the scheduler

The system runs the serial queue during configured maintenance windows when
Auto-Update is on. Monitor progress and pause reasons in the status bar.

See [docs/gradual-rollout.md](docs/gradual-rollout.md) for rollout details.

### Manual Updates

Click the **Update** button on any AP, CPE, or switch in the device table to trigger an immediate firmware push:
- Updates start immediately (no maintenance window required)
- Manager reboots the device before the update, then it reboots into the new firmware
- Useful for emergency updates, testing new firmware, or updating specific devices outside the schedule

Choose the bank mode before starting. Each device reboots and completes recovery
before its firmware update begins.

### Signal Monitoring

The main page displays real-time signal strength and distance data for all APs and CPEs:
- **Signal Chart** — Scatter plot of signal strength vs distance, color-coded by health (strong / low / critical / offline)
- **Device Table** — All devices with current signal dBm, health status, and update controls

Background polling keeps data current. Check here before scheduling updates to understand current network health.

## Documentation

For AI-assisted installation and operation, see the [agent prompt](docs/agent-prompt.md) and [agent setup guide](docs/agent-setup.md).

- **[Quickstart](docs/quickstart.md)** — Install to first device polled in ~10 minutes
- **[Post-Deploy Checklist](docs/post-deploy-checklist.md)** — 5-minute smoke test after install
- **[Deployment Guide](docs/deployment.md)** — HTTPS and environment variables
- **[Scheduled firmware queue](docs/gradual-rollout.md)** — Queue order, window cutoff, and recovery
- **[Release System](docs/release-system.md)** — Release channels, versioning, and self-update behavior
- **[API Reference](docs/api.md)** — REST endpoints and WebSocket protocol
- **[Architecture](docs/architecture.md)** — System design and data flow
- **[Troubleshooting](docs/troubleshooting.md)** — Top failure modes with symptom → diagnose → recover

## API Integration

Key endpoints for automation and monitoring:
- `POST /api/start-update` — Trigger manual update
- `GET /api/scheduler/status` — Check scheduler state
- `GET /api/scheduler/preview` — Preview the next scheduled firmware window
- `WebSocket /ws` — Real-time updates

Full API docs: [docs/api.md](docs/api.md)

## For Developers

```bash
# Local dev with auto-reload
uvicorn updater.app:app --reload --port 8000

# Run tests
pytest -v
```

Live dev validation is documented in [docs/dev-hardware-validation.md](docs/dev-hardware-validation.md). The merge-gating lane uses explicit shared-dev credentials and dedicated lab-device IPs; it does not assume `admin/admin`.

### Rust 2.0 development backups

The Rust service keeps its recovery key in `keys/` beside the default
database directory, `data/`. Set `key_dir` in the Manager TOML file or use
`MANAGER_KEY_DIR` to override it. Create the parent directory first for a
custom path. Manager creates the key directory with mode `0700`. It refuses
to start if the directory is inside the database directory or permits group
or world access.

The proposed Manager 2.0 disaster recovery design will exclude `keys/` from
installation backups and use an encrypted bundle with an offline recovery key.
The bundle and off-host transfer are not implemented yet. Until they ship,
continue backing up `keys/` separately and keep its recovery material offline.
See the [Manager disaster recovery design](docs/design/1261-manager-dr.md). If an
earlier Rust development build stored the key in `data/manager.db.keys/`, stop
Manager and move that directory to the configured key path before you restart.
For a custom database path, the old key directory was the database path with
`.keys` appended.

## Development Workflow

All work happens on feature branches off `main`:

1. Create a feature branch from `main`
2. Make changes and run tests (`pytest -v`)
3. Open a PR targeting `main`

### Release Channels

The app supports two self-update channels (Settings > Updates):
- **Stable** (default) — Only tagged stable releases
- **Dev** — Includes pre-releases for early testing

## License

[Elastic License 2.0 (ELv2)](LICENSE) — free to use and modify, but you may not offer it as a managed service or repackage it for sale.
