# Deployment

## Prerequisites

Tested on **Debian 12**. Other Linux distributions with Docker may work, but
Debian 12 is the recommended easy path and the only one we actively promote
for one-click app updates from the UI.

Required:
- Docker Engine 20.10+
- Docker Compose V2 (`docker compose`)
- git

## Quick Start

### Recommended easy path: automated install (fresh server)

```bash
curl -sSL https://raw.githubusercontent.com/sixtyops/manager/main/scripts/install.sh \
  | sudo bash
```

This installs Docker if needed, clones the repo to `/opt/sixtyops`, builds
and starts all services in standalone mode, and creates a systemd service
for auto-start on boot.

It also creates the install shape the in-app **Update** button expects:
mounted repo, Docker Compose stack, and host access to rebuild/restart cleanly.

### Manual install

```bash
git clone https://github.com/sixtyops/manager.git
cd manager
./deploy.sh
```

`deploy.sh` creates the required directories, builds the Docker images, and starts all services in standalone mode (app + nginx + certbot).

### Docker image (you manage updates manually)

To run the prebuilt image directly — no git clone, no bundled nginx — pin a
version (find the current tag on the [install page](https://sixtyops.net/#download)
or the [Releases](https://github.com/sixtyops/manager/releases) page) and bring
your own reverse proxy:

```bash
docker run -d --name sixtyops --restart unless-stopped \
  -p 127.0.0.1:8000:8000 \
  -v sixtyops-data:/app/data \
  -v sixtyops-firmware:/app/firmware \
  -v sixtyops-backups:/app/backups \
  ghcr.io/sixtyops/manager:<version>
```

Front it with your reverse proxy (TLS) pointing at `127.0.0.1:8000`. State lives
in the three named volumes. An update can migrate the database. For
OIDC/SSO, pass the `OIDC_*` env vars (see [Environment Variables](#environment-variables)).
Update it yourself with [Updating an image-based install](#updating-an-image-based-install).

### Which install should I use?

- **`install.sh`** (git + compose + bundled nginx) if you want the in-app
  **Update** button to apply updates for you. This is the recommended path.
- **Docker image** (above) if you'd rather manage updates yourself by pulling a
  new tag. The in-app updater will show you the exact pull/recreate command but
  won't self-apply (no socket/repo by design — the app never holds host-root).
- **Other Linux distributions** if you have an existing standard to follow.
  Supported behavior depends on install shape, not distro name: if you mirror
  the managed repo + Compose install, one-click app updates can work; if not,
  the UI will show manual update steps instead.

## Initial Setup

After starting the services, open `https://your-server-ip` in a browser. Accept the self-signed certificate warning — this certificate is suitable for private network deployments and can optionally be replaced with a Let's Encrypt certificate in step 3.

**1. Create admin password**

Set your admin password on the first-run setup screen.

<!-- screenshot: password setup screen -->

**2. Dashboard**

After login you'll land on the main dashboard. The setup wizard runs automatically on first login.

<!-- screenshot: main dashboard -->

**3. HTTPS certificate (optional upgrade)**

HTTPS works out of the box with a self-signed certificate, which is recommended for private network deployments. The setup wizard offers an optional Let's Encrypt configuration for a browser-trusted certificate. The built-in flow uses HTTP-01 validation (requires port 80 reachable from the internet). For private networks, you can use certbot with DNS-01 validation instead — it works without any inbound internet access by proving domain ownership via a DNS TXT record. The bundled certbot service handles automatic renewal.

<!-- screenshot: HTTPS certificate wizard step -->

**4. Add tower sites and devices**

Add your tower sites, then add APs by IP address with their credentials.

<!-- screenshot: add tower site / AP screen -->

**5. Upload firmware**

Upload firmware files on the Firmware tab. The system auto-detects which device models each file applies to.

<!-- screenshot: firmware upload screen -->

## Docker Compose Files

The project ships two compose files:

| File | Purpose |
|------|---------|
| `docker-compose.yml` | Base: app on port 8000 and bundled nginx with no published ports. Use behind your own reverse proxy. |
| `docker-compose.standalone.yml` | Overlay: publishes nginx on 80/443 and adds certbot. Use for standalone deployments. |

### Behind your own proxy

```bash
docker compose up -d --build
```

Starts the application on port 8000 and the bundled nginx (with no published ports). Your reverse proxy forwards to `localhost:8000` and handles TLS.

If you prefer to route through the bundled nginx on custom ports (e.g., so the app's SSL management UI still works), create a `docker-compose.override.yml`:

```yaml
services:
  nginx:
    ports:
      - "8443:443"
      - "8080:80"
```

Then `docker compose up -d --build` exposes nginx on those ports. Your external proxy forwards to `localhost:8443` instead of `localhost:8000`.

### Standalone mode (bundled nginx + Let's Encrypt)

```bash
docker compose -f docker-compose.yml -f docker-compose.standalone.yml up -d --build
```

Starts three services:

| Service | Image | Purpose |
|---------|-------|---------|
| `sixtyops-mgmt` | Built from `Dockerfile` | The application (FastAPI on port 8000) |
| `nginx` | `nginx:1.31.9-alpine` | Reverse proxy, HTTPS termination, WebSocket upgrade |
| `certbot` | `certbot/certbot` | Let's Encrypt certificate auto-renewal (every 12h) |

`install.sh` and `deploy.sh` use standalone mode by default.

## Volumes & Data

All host paths (left side of `:`) can be changed to suit your setup.

### All modes

| Host path | Container path | Contents |
|-----------|---------------|----------|
| `./firmware` | `/app/firmware` | Uploaded firmware files |
| `./data` | `/app/data` | SQLite database (`sixtyops.db`) |
| `./backups` | `/app/backups` | Backup staging directory (temporary) |

### Standalone mode (additional volumes)

| Host path | Container path | Contents |
|-----------|---------------|----------|
| `./nginx/conf.d` | `/etc/nginx/conf.d` (nginx) and `/app/nginx-conf` (app) | Nginx site config |
| `./nginx/ssl` | `/etc/nginx/ssl` | Self-signed certificate (initial boot) |
| `./certbot/www` | `/var/www/certbot` | ACME challenge files |
| `./certbot/conf` | `/etc/letsencrypt` | Let's Encrypt certificates |

The application container runs as `appuser` (UID/GID 1500). Docker bind mounts use host-side permissions, so these directories must be owned by UID 1500 for the container to write to them. The install and deploy scripts handle this automatically. If you create directories manually:

```bash
sudo chown 1500:1500 data firmware backups nginx/conf.d
sudo chmod 700 data
```

Back up `./data` and `./firmware` outside the install directory. The `./data`
directory contains the database and the encryption key returned by
`updater.crypto.key_path()` (`./data/.encryption_key`). Keep the key with the
database so the Manager can read saved credentials after a restore.

## Environment Variables

### Authentication

| Variable | Required | Default | Description |
|----------|----------|---------|-------------|
| `ADMIN_USERNAME` | Yes | — | Local admin username |
| `ADMIN_PASSWORD` | No | — | Admin password (plaintext or bcrypt hash). If unset, you'll be prompted to create one on first run via the web UI. |

To use a bcrypt-hashed password:

```bash
python -c "from passlib.hash import bcrypt; print(bcrypt.hash('yourpassword'))"
```

### Server

| Variable | Default | Description |
|----------|---------|-------------|
| `PORT` | `8000` | HTTP server port (inside the container) |
| `GITHUB_REPO` | `sixtyops/manager` | GitHub repo for auto-update checks |
| `AUTOUPDATE_CHECK_INTERVAL` | `604800` (7 days) | Seconds between release checks |

## Reverse Proxy

### Standalone nginx (bundled)

In standalone mode, the included nginx container handles everything out of the box:
- HTTP → HTTPS redirect
- TLS 1.2/1.3 with strong ciphers
- WebSocket upgrade at `/ws`
- `client_max_body_size 500M` for firmware uploads
- Security headers (X-Frame-Options, X-Content-Type-Options, etc.)
- Let's Encrypt ACME challenge passthrough

No additional configuration is needed.

### Using your own reverse proxy

Use the base `docker-compose.yml` without the standalone overlay:

```bash
docker compose up -d --build
```

The app listens on `localhost:8000`. Configure your proxy to forward to it with these requirements:

| Requirement | Value | Why |
|-------------|-------|-----|
| Upstream | `http://localhost:8000` | App listens on port 8000 |
| WebSocket upgrade | `/ws` path, long timeout | Real-time status updates |
| Max body size | 500 MB | Firmware file uploads |
| Host header | `$http_host` (not `$host`) | Preserves the client's host **and port** so the CSRF Origin check matches on custom-port publishes (e.g. `8443:443`) |
| Forwarded headers | `X-Real-IP`, `X-Forwarded-For`, `X-Forwarded-Proto` | IP-based rate limiting, HTTPS detection |

**Caddy example** (`Caddyfile`):

```
tachyon.example.com {
    reverse_proxy localhost:8000
}
```

Caddy handles WebSocket upgrade, large uploads, and HTTPS certificates automatically.

**nginx example**:

```nginx
server {
    listen 443 ssl http2;
    server_name tachyon.example.com;

    ssl_certificate /path/to/cert.pem;
    ssl_certificate_key /path/to/key.pem;

    client_max_body_size 500M;

    location /ws {
        proxy_pass http://127.0.0.1:8000;
        proxy_http_version 1.1;
        proxy_set_header Upgrade $http_upgrade;
        proxy_set_header Connection "upgrade";
        proxy_set_header Host $http_host;
        proxy_set_header X-Real-IP $remote_addr;
        proxy_set_header X-Forwarded-For $proxy_add_x_forwarded_for;
        proxy_set_header X-Forwarded-Proto $scheme;
        proxy_read_timeout 86400;
    }

    location / {
        proxy_pass http://127.0.0.1:8000;
        proxy_http_version 1.1;
        proxy_set_header Host $http_host;
        proxy_set_header X-Real-IP $remote_addr;
        proxy_set_header X-Forwarded-For $proxy_add_x_forwarded_for;
        proxy_set_header X-Forwarded-Proto $scheme;
    }
}
```

### No reverse proxy (direct port access)

For testing or internal networks where TLS is handled elsewhere (e.g., a VPN), use the base compose file and access the app directly over HTTP:

```bash
docker compose up -d --build
# Access on http://your-server:8000
```

This works but has no TLS for the web UI. A reverse proxy with HTTPS is recommended for any production or internet-facing deployment.

## SSL/TLS

In standalone mode, the nginx entrypoint generates a self-signed certificate on first boot so HTTPS works immediately. This is the default and is suitable for private network deployments. You can optionally configure Let's Encrypt through the setup wizard (or the SSL setup page under Settings) to obtain a browser-trusted certificate. The built-in flow uses HTTP-01 validation (port 80 must be reachable from the internet). For private networks, use certbot with a DNS-01 plugin to obtain trusted certificates without any inbound internet access.

The certbot container checks for renewal every 12 hours. Certificates renew automatically before expiry.

## Bare Metal

If you prefer to run without Docker:

### Requirements

- Python 3.9+
- `curl` (device HTTPS communication)
- `ping` (optional, connectivity checks)

### Install

```bash
python3 -m venv venv
source venv/bin/activate
pip install -r requirements.txt
pip install -e .
```

### Run

```bash
# Using the entry point
firmware-updater

# Or directly
python -m updater.app

# Custom port
PORT=8080 firmware-updater
```

The server listens on `0.0.0.0:8000` by default. You will need to provide your own reverse proxy and TLS termination.

### Development mode

```bash
uvicorn updater.app:app --reload --port 8000
```

## Database

SQLite. The database file (`sixtyops.db`) is created automatically on first run in the working directory (or `/app/data/` in Docker).

Schema migrations run automatically on startup. No manual database setup is required.

### Bridge export

A later release uses a new schema. That schema cannot open the current
database. Before you install it, export a bridge archive:

1. Sign in as an admin.
2. Send `POST /api/backup/bridge` with `{"passphrase": "..."}` in the JSON body.
   Use a passphrase of 8 or more characters.
3. Keep the downloaded `.bridge` file and the passphrase in a safe place.

The archive holds devices, credentials, users, settings, firmware history, job
history, and the credential encryption key. It does not hold API tokens or
telemetry. [bridge-format.md](bridge-format.md) defines the format.

## Network Requirements

The server needs HTTPS access (port 443) to all managed devices. Tachyon devices use self-signed TLS certificates, which the client handles with curl's `-k` flag.

Optional outbound connections:
- `ip-api.com` and `zippopotam.us` for geolocation
- `api.weather.gov` for weather forecasts
- `api.github.com` for auto-update release checks
- NTP servers for time validation

## Auto-Updates

The application can check GitHub for new releases and update itself automatically when running in Docker.

### How it works

1. A background service checks `https://api.github.com/repos/{GITHUB_REPO}/releases/latest` on a configurable interval (default: every 7 days)
2. If a newer version is found, the UI displays a notification via WebSocket
3. An admin can apply the update from the UI or via `POST /api/updates/apply`
4. The update pulls the latest Docker image and recreates the container

### Safety checks

The system will **not** apply updates when:
- A firmware rollout is in progress or paused
- The current time falls within a configured firmware maintenance window

### Docker requirements

For automatic updates, the container needs access to the Docker socket and compose file(s):

```yaml
volumes:
  - /var/run/docker.sock:/var/run/docker.sock
  - ./docker-compose.yml:/app/docker-compose.yml:ro
```

In standalone mode, the overlay also mounts `docker-compose.standalone.yml`. The auto-updater detects this file and includes it automatically when running `docker compose up`.

If the Docker socket is not mounted, the API returns manual commands to run on the host instead — tailored to your deployment style (see below).

Enable or disable auto-update checking in the Settings UI (`autoupdate_enabled`).

### Updating an image-based install

For Manager 2.0, use [Compose upgrade and rollback](#manager-20-compose-upgrade-and-rollback).

If you run the Python 1.x image directly (the [Docker image](#docker-image-you-manage-updates-manually)
quick start), the in-app updater can't self-apply — it has no Docker socket or
repo. The **Update** panel shows the pull command plus recreate guidance instead.

**1. Back up the data volume first.** Snapshot the *whole* `sixtyops-data` volume
— it holds both the SQLite DB **and** the `.encryption_key` that decrypts device
credentials, so a DB-file-only copy can't be restored on its own. Confirm the
archive is non-empty before you touch the running container:

```bash
docker run --rm -v sixtyops-data:/d -v "$PWD":/b alpine \
  tar czf /b/sixtyops-data-$(date +%Y%m%d-%H%M%S).tgz -C /d .
ls -lh sixtyops-data-*.tgz    # verify a non-empty archive before continuing
```

**2. Pull the new tag and recreate the container.** Compose-managed installs are
just `docker compose pull && docker compose up -d`. For a plain `docker run`,
re-pass the *same* volumes, published port, and **all** the env you originally set
(`OIDC_*`, plus any `ADMIN_*`, `PORT`, `GITHUB_REPO`, `AUTOUPDATE_*`, `SIXTYOPS_*`,
`TZ`, …) — your original `docker run` command is the source of truth. To carry the
env forward without hand-copying secrets, snapshot it from the running container
(dropping the base-image vars the new image re-supplies), then rename the old
container to free its name:

```bash
docker pull ghcr.io/sixtyops/manager:<new-tag>
# Snapshot every runtime var to a private file — it holds secrets (OIDC client
# secret, admin password, tokens). umask 077 makes app-env 0600 at creation;
# grep -v drops the base-image vars the new image re-supplies.
umask 077
docker inspect sixtyops --format '{{range .Config.Env}}{{println .}}{{end}}' \
  | grep -vE '^(PATH|HOME|HOSTNAME|TERM|LANG|GPG_KEY|PYTHON_)' > app-env
cut -d= -f1 app-env   # sanity-check, names only (no secrets printed): must list everything you set (OIDC_*, ADMIN_*, PORT, …)
docker stop sixtyops && docker rename sixtyops sixtyops-previous
docker run -d --name sixtyops --restart unless-stopped \
  -p 127.0.0.1:8000:8000 \
  -v sixtyops-data:/app/data -v sixtyops-firmware:/app/firmware -v sixtyops-backups:/app/backups \
  --env-file app-env ghcr.io/sixtyops/manager:<new-tag>
```

Keep your original `-p` mapping exactly — **both sides**. The host side is whatever
your reverse proxy points at; the container side must equal your `PORT` (default
`8000`), so if you set `PORT`, use `-p <host-port>:$PORT` (the `8000:8000` above is
only the default). Mismatch the container side and the app comes up on a port nothing
is published to — silently unreachable. The app migrates the database in the
named volume on startup.

**3. Wait for health, then verify.** On a cold start the app needs a few seconds —
poll `/healthz` until it's ready rather than checking immediately, or an empty /
`connection refused` response will look like a failure when the deploy actually
succeeded. Hit the app's **own published port** (the `127.0.0.1:<port>` you bound),
not the public hostname or a shared `localhost:443` — on a multi-service host those
can land on a different reverse proxy and return a misleading 404:

```bash
until curl -sf http://127.0.0.1:8000/healthz >/dev/null; do sleep 1; done
curl -s http://127.0.0.1:8000/healthz                                   # {"status":"ok","db":"ok"}
docker exec sixtyops python -c "import updater; print(updater.__version__)"
```

The previous container shares the migrated database. Before you run older
code, follow the [1.x recovery checks](self-update-signing.md#if-a-bad-release-ships).
After you verify the update, run `docker rm sixtyops-previous && rm app-env`.

For a clean, reproducible production setup, manage the container with a small
pinned-image `docker-compose.yml` that declares the existing named volumes as
`external: true`. Then updates are just `docker compose pull && docker compose up -d`,
and the pinned tag is committed alongside the rest of your config.

> These commands assume your shell can run `docker` (prefix with `sudo` if your
> host requires it). `app-env` is a private (0600) scratch file in your working
> directory, so a plain `>` redirect is right — it stays owned by your user and
> readable by the recreate and cleanup steps. When a step instead writes to a
> root-owned path, keep the writing process under `sudo` (e.g. `... | sudo tee
> file`), not the shell redirect.

## Manager 2.0 Compose upgrade and rollback

Restore the old image with its pre-upgrade `db` and `keys` directories.
Manager 2.0 runs forward-only SQLx migrations at startup. The old image
exits with code 1 if the database records a migration the image lacks.
An image swap alone cannot undo a migration.

**Get operator approval before a production rollback.** The restored
database loses all writes since the backup. Those writes remain in the
directories you move aside.

### Before the upgrade

Run Compose commands from the project directory. Set `service` to the
Manager service name. Set `backup` to an absolute path for a new archive
in a private directory outside both bind mounts.

1. Keep the old image and record its immutable reference and image ID.
   Read the running image ID with
   `docker inspect --format '{{.Image}}' "$(docker compose ps -q "$service")"`.
2. Run `docker compose stop "$service"`. Record the database migration level
   with `SELECT max(version) FROM _sqlx_migrations;`. Record the device
   count with `SELECT count(*) FROM devices;`.
3. From the parent of the bind-mounted directories, run
   `tar --numeric-owner -czpf "$backup" db keys`.
4. Test-extract the archive into an empty private directory. Verify the
   keys and confirm the extracted database has the recorded migration level.
   Stop if the backup fails either check.

### Upgrade

1. Set the Compose service image to the new image. Run
   `docker compose up -d --force-recreate "$service"`.
2. Wait for the service to become healthy. Check that `/healthz` returns
   `{"status":"ok","db":"ok"}`. It has no version field. Verify the
   running image ID and migration level with the checks above.

### Roll back

1. Run `docker compose stop "$service"`. Move both `db` and `keys` to a
   separate private directory. Keep them.
2. From their original parent directory, run
   `tar --numeric-owner -xzpf "$backup"`. Verify ownership and permissions.
3. Set the Compose service image to the saved immutable reference. Run
   `docker compose up -d --force-recreate "$service"`.
4. Wait for the service to become healthy. Check `/healthz` as above.
   Confirm the image ID, migration level and device count match the
   pre-upgrade values.

On 2026-12-15, the [#1515](https://github.com/sixtyops/manager/issues/1515#issuecomment-7742615140)
rehearsal on sixtyops manager dev added migration 42. Rollback took 8 seconds.
The service passed the health check. The image ID, migration level and
device count matched the pre-upgrade values.

## Publishing a Release

See [docs/release-system.md](release-system.md) for the full release workflow, including dev pre-releases and stable releases via GitHub Actions.
