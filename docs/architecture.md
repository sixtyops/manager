# Architecture

This page describes the current source tree. It does not confirm that every
behavior described here is deployed. Pending work appears in a target section.

## Overview

SixtyOps Manager is a FastAPI application with an async-first architecture. The backend is Python, the frontend is server-rendered HTML with vanilla JavaScript, and real-time updates flow over WebSocket.

## Code Promotion Flow

Code moves from a feature branch to `main`, then through dev and stable
releases. Code pull requests that match the CI path filters run unit tests and
build the Docker image. Docs-only changes are excluded. Installer smoke runs
only when one of its listed paths changes.

```
feature branch  →  PR (CI; installer smoke when relevant)  →  main  →  dev tag (vX.Y.Z-devN)  →  stable tag (vX.Y.Z)  →  customer install
```

- **PR → main:** code pull requests that match the CI path filters run unit tests and build the Docker image. Installer smoke runs only when one of its listed paths changes.
- **main → dev release:** a maintainer pushes a `vX.Y.Z-devN` tag. The release workflow publishes a pre-release and Docker image.
- **dev → stable release:** after dev testing, a maintainer starts the release workflow with `confirm=RELEASE` to publish a stable tag and image.

The release checker offers a newer release when automatic checks are enabled.
An administrator starts an available update from Settings. The install type
determines whether Manager can apply it or shows host steps. See
[release-system.md](release-system.md) for release details and
[dev-hardware-validation.md](dev-hardware-validation.md) for the hardware test
surface.

Use stable release tags for customer installs. Never install `main` HEAD on a
customer system.

```
┌─────────────────────────────────────┐
│     Browser (HTML/JS Templates)     │
│  login.html │ monitor.html │ setup  │
└──────────────┬──────────────────────┘
               │ HTTP + WebSocket
┌──────────────▼──────────────────────┐
│       FastAPI App (app.py)          │
│  REST API │ WebSocket │ Templates   │
└──┬────┬───────┬───────┬─────────────┘
   │    │       │       │
┌──▼──┐   ┌────▼────┐   ┌──▼───┐
│Auth │   │Scheduler│   │Poller│
└──┬──┘   └────┬────┘   └──┬───┘
   │           │           │
   └───────────┴─────┬─────┘
                     ▼
             SQLite (database)

Scheduler ── HTTPS/curl ──┐
Poller ────── HTTPS/curl ──┴──> Network Devices
```

## Modules

### `app.py` - HTTP and WebSocket Server

The main FastAPI application. Handles all routing, serves HTML templates, manages WebSocket connections, and coordinates update jobs.

Key responsibilities:
- 30+ REST endpoints for sites, APs, CPEs, firmware, updates, settings, rollouts
- WebSocket broadcast to all connected clients
- Update job orchestration with serial CPE, AP, then switch ordering

### `tachyon.py` - Device Communication

**Key points:** The Tachyon driver uses HTTPS through curl for device TLS
compatibility. Its client lives in `updater/vendors/tachyon/client.py`.

**Detail:** Login and authenticated HTTP requests start
`curl --disable --config -`. A private stdin pipe carries quoted options,
cookies, login credentials, JSON bodies, and
firmware multipart fields. Curl does not load the user curl configuration.
The serializer escapes quotes, backslashes, and supported whitespace. It
rejects unsupported control characters before the subprocess starts.
No login or authenticated HTTP request value appears in process arguments.
Unauthenticated reboot probes carry no credentials. Curl errors expose exit
codes without raw stderr. Config request failures return a fixed message and
HTTP status, without the device response body. Login uses a temporary cookie
jar and removes it in `finally`. No persistent request configuration file
is written.

The request timeout remains 30 seconds by default. Firmware uploads use
300 seconds and retry transport failures up to three times, with 30 and 60
second delays. Device rejection does not retry. `TACHYON_VERIFY_SSL` controls
certificate verification. This transport needs exact-head AP and switch bench
proof before merge; offline mock tests do not establish device compatibility.

Update sequence per device:
1. Login and get session token
2. Fetch device info (model, firmware version, MAC, bank status)
3. Upload firmware file via multipart PUT
4. Trigger installation with optional force/reset flags
5. Wait for reboot (poll until device responds)
6. Verify new firmware version

### `scheduler.py` - Automatic Update Scheduler

Background task that checks every 60 seconds whether to start an update. Enforces safety conditions before running:

- Schedule enabled and within configured day/time window
- System clock validated against NTP sources
- Weather conditions acceptable (optional temperature check)
- Firmware files selected
- The queue has not reached its cutoff or recorded a failure for this maintenance window

Manages the scheduled serial queue. It processes CPEs, APs, then switches, one device at a time. The first used windows for new firmware families or artifacts use the 30–120 minute ramp. A persisted cutoff stops new starts and lets active recovery finish. A failure stops the queue; after resume, the failed device is checked first. Firmware Hold remains in force. `tests/test_rollout_invariants.py` guards queue safety.

### `poller.py` - Network Discovery

Background task that polls all APs every 60 seconds. Discovers connected CPEs, collects signal metrics, and broadcasts topology updates over WebSocket. Polls up to 5 APs concurrently.

### `database.py` - Data Layer

SQLite database with schema creation, migrations, and CRUD helpers for inventory, jobs, auth, and config backups.

### `auth.py` - Authentication

Web login authentication for the management UI. Supports local username/password and optional OIDC SSO. Sessions are stored in SQLite with a 24-hour TTL and validated for both HTTP and WebSocket requests.

### `models.py` - Data Models

Pydantic models for API validation: `Device`, `CPEInfo`, `APWithCPEs`, `NetworkTopology`. Enums for `DeviceType` and `SignalHealth`.

### `services.py` - External Integrations

Helpers for IP geolocation, weather forecasts (weather.gov), timezone detection, and NTP time validation.

### `slack.py` - Slack Notifications

Sends rich webhook notifications on job completion with success/failure counts, failed device details, queue progress, and next scheduled job info. Configured via `slack_webhook_url` in settings.

### `release_checker.py` - Release checks and application updates

When automatic checks are enabled, the background checker reads GitHub
Releases. The stable channel checks the latest non-prerelease release. The dev
channel checks recent releases, including prereleases. Manager compares the
release version with its current version and reports a newer version in the
Settings UI. Checking for a release does not apply it.

An administrator can start an available update from Settings. Appliance mode
pulls the release image and swaps containers with guarded recovery. Other
installations can apply in-app only when the Docker socket and a mounted Git
repository are available; this path verifies the signed release tag before
checkout and uses a watchdog to build, restart, and roll back if health checks
fail. Otherwise, the UI provides host steps: pull and recreate an image-based
container, or fetch the tag and rebuild a source install with Compose. Appliance
version requirements in release notes can block an incompatible update.

## Key Design Decisions

**Async everywhere** - All I/O uses asyncio. Device communication runs curl as async subprocesses. Database calls are synchronous but fast (local SQLite).

**WebSocket broadcast** - All connected clients receive every status update. The server maintains a set of active WebSocket connections and broadcasts to all on any state change.

**Serial updates** - Scheduled work processes CPEs before APs and switches, one device write and recovery sequence at a time.

**Scheduled queue** - Scheduled work uses the current inventory and selected firmware. It applies the configured ramp to first used windows, stops new starts at cutoff, and stops after a failed check. After resume, Manager checks the failed device first.

**curl for device communication** - The Tachyon driver uses curl to handle device TLS compatibility.

## Frontend

Jinja2 renders the login, monitor, password setup, and SSL setup pages. On the
first visit to the main page, Manager opens App Settings. The password setup
page handles initial password creation. The legacy `/setup-wizard` URL redirects
to the main page.

Key templates:
- `login.html` - Authentication form
- `monitor.html` - Main UI with firmware, update, auto-update, and network topology
- `setup.html` - Create or change the admin password
- `ssl_setup.html` - SSL certificate setup

JavaScript in `static/js/` handles WebSocket connections and real-time DOM updates. No build step or framework dependencies.

## Target state (not yet built)

2026-12-03. Epic: [#316](https://github.com/sixtyops/manager/issues/316). Work:
[#944](https://github.com/sixtyops/manager/issues/944).

The scoped `dev-bench` workflow is pending. It will run release bench checks on
the Manager dev host. Do not treat the workflow or its proof as available until
this work ships.
