# Agent setup

Follow this guide when an AI agent installs and starts SixtyOps Manager with human help. The human approves every write step and types all secrets directly.

SixtyOps Manager uses the MIT license and comes with no warranty.

Vendors in code are Tachyon, Cambium, and MikroTik. Support is not equal. Tachyon has an implemented driver in `updater/vendors/tachyon/` for `TNA-301`, `TNA-302`, `TNA-303x`, `TNA-303L`, `TNA-303L-65`, and `TNS-100`. Cambium (`updater/vendors/cambium/`) and MikroTik (`updater/vendors/mikrotik/`) are placeholder drivers in code that raise `NotImplementedError`.

Rust 2.0.0 code in `rust/` is development work. Do not install or build `rust/` for production use.

## Approval and secret handling

1. Ask for human approval before every write. Show the exact command, target host or path, and expected change, then wait.
2. Never ask the human to paste passwords, API tokens, private keys, or `.encryption_key` into chat.
3. Never print secrets, put secrets on a command line, write them to logs, or commit them to git.
4. Have the human type the Manager admin password, device credentials, OIDC client secrets, and any optional `SIXTYOPS_GH_TOKEN` directly into the browser UI, local terminal, or local root-owned or `0600` file.
5. State only facts that you verify in the repository or command output. Write "unknown" if you cannot verify a fact.

## Prerequisites

Check these items with read-only commands before running the installer:

- Host OS: Debian 12 with `sudo` access is the tested path. Other Linux distributions with Docker may work, but one-click in-app updates expect the managed git and Docker Compose layout from `scripts/install.sh`.
- Required tools: Docker Engine 20.10 or newer, Docker Compose V2 (`docker compose`), and `git`. `scripts/install.sh` installs Docker and `git` if missing, and exits if `docker compose` is absent.
- Network ports: ports `80` and `443` must be free on the host for standalone mode. If you run behind your own reverse proxy, forward to `127.0.0.1:8000` instead (see [deployment.md](deployment.md)).
- Device reachability: the host must reach each managed device over HTTPS on port `443`. Test with `curl -k https://<device-ip>/` before onboarding.
- First device: have one AP or switch IP address ready. The human enters its credentials in the web UI.
- Hardware security keys: use them for host SSH, GitHub, and admin accounts where those systems support them.

## Hardware security keys

SixtyOps Manager does not provide FIDO2/WebAuthn login. Manager supports local username and password login, plus optional OIDC SSO ([oidc-setup.md](oidc-setup.md)).

Protect host SSH, GitHub, and admin accounts with hardware security keys where those systems support them. Manager local login uses a password. OIDC sign-in uses the identity provider's authentication.

### Key enrollment

1. Enroll two hardware security keys on each supported system. Use one primary key daily and store the backup key offline in a separate physical location.
2. Check host OpenSSH support (for example `ed25519-sk`) with `ssh -V` before changing SSH authentication. Exact support on an unchecked host is unknown until you inspect it.
3. Test login with both enrolled keys in separate sessions before you disable password or legacy login methods.

### Key recovery

1. Keep an out-of-band host console path for SSH recovery.
2. Store offline recovery codes for GitHub and any identity provider in a secure physical location.
3. If an operator loses a key, remove that key immediately from `authorized_keys`, GitHub, and admin accounts, then enroll a replacement second key.

## Release choice

The shipped installer (`scripts/install.sh`) clones or resets `/opt/sixtyops` (`SIXTYOPS_INSTALL_DIR`) to the `main` branch (`SIXTYOPS_BRANCH=main`). This layout enables the in-app **Settings > Updates** flow.

If the human wants a pinned release tag instead of `main`, do not use `scripts/install.sh`. Run the prebuilt image `ghcr.io/sixtyops/manager:<version>` behind your own reverse proxy and apply container updates manually ([deployment.md](deployment.md)).

Do not install from `rust/`. Rust 2.0.0 is development work.

## Install

1. Download the shipped installer and review it with the human before running it:

```bash
curl -sSL https://raw.githubusercontent.com/sixtyops/manager/main/scripts/install.sh -o /tmp/sixtyops-install.sh
```

2. Get human approval, then run the installer as root:

```bash
sudo bash /tmp/sixtyops-install.sh
```

`scripts/install.sh` performs these actions:

- Installs Docker (from `get.docker.com`) and `git` (via `apt-get`) if missing, and checks for `docker compose`.
- Clones `https://github.com/sixtyops/manager.git` (`main`) to `/opt/sixtyops`, or resets an existing install directory to `origin/main`.
- Creates `firmware`, `data` (mode `0700`), `backups`, `nginx/ssl`, `nginx/conf.d`, `certbot/www`, and `certbot/conf`, and sets UID/GID `1500` ownership on `data`, `firmware`, `backups`, `nginx/conf.d`, and `.git`.
- Strips any optional `SIXTYOPS_GH_TOKEN` from `.git/config` and sets `.git/config` to mode `0600`.
- Runs `docker compose -f docker-compose.yml -f docker-compose.standalone.yml up -d --build`.
- Waits up to 60 seconds for `https://localhost/login` to return HTTP `200` or `302`.
- Creates and enables `/etc/systemd/system/sixtyops.service` when `systemd` is active.

3. Remove the downloaded script file after review and install:

```bash
rm -f /tmp/sixtyops-install.sh
```

Optional installer environment variables are `SIXTYOPS_INSTALL_DIR` (default `/opt/sixtyops`), `SIXTYOPS_BRANCH` (default `main`), `SIXTYOPS_REPO_URL`, and `SIXTYOPS_GH_TOKEN`. If the human wants `SIXTYOPS_GH_TOKEN` for higher GitHub API rate limits, the human sets it directly in `/opt/sixtyops/.env` or the local shell, never in chat.

## First-run setup

Have the human perform all credential and browser steps directly:

1. Open `https://<server-ip>` in a browser and accept the self-signed certificate warning.
2. On `/setup` (redirected from `/login` on first run), create the admin password. The password requires at least 12 characters. The default username is `admin` (`ADMIN_USERNAME`).
3. Sign in. App Settings opens at **System > HTTPS**. Keep the self-signed certificate for private networks, or configure Let's Encrypt. The built-in Let's Encrypt flow uses HTTP-01 and requires port `80` from the internet. Use DNS-01 for trusted certificates on private networks ([deployment.md](deployment.md)).
4. Configure SSO under **Settings > SSO / OIDC** if your site uses an identity provider ([oidc-setup.md](oidc-setup.md)).
5. Close App Settings. In **Add APs & Switches** (top-left of the dashboard), enter one device IP, username (default `root` for Tachyon), and password, then select **Add APs & Switches**.
6. Back up `/opt/sixtyops/data` and `/opt/sixtyops/firmware` outside `/opt/sixtyops`. Keep `/opt/sixtyops/data/.encryption_key` with `/opt/sixtyops/data/sixtyops.db` so Manager can decrypt device credentials after a restore.
7. Keep Auto-Update off until verification passes and the human approves a maintenance window. Scheduled updates run one serial queue (CPEs, then APs, then switches, one device at a time) using one bank. A failure stops the queue until the human resolves it ([gradual-rollout.md](gradual-rollout.md)).

## Verification

Run these read-only checks on the host:

```bash
cd /opt/sixtyops
docker compose -f docker-compose.yml -f docker-compose.standalone.yml ps
curl -sf http://127.0.0.1:8000/healthz
curl -sk -o /dev/null -w "%{http_code}\n" https://localhost/login
systemctl status sixtyops --no-pager
```

Confirm each result:

- Containers `sixtyops-management`, `sixtyops-nginx`, and `sixtyops-certbot` are running, with `sixtyops-management` and `sixtyops-nginx` healthy.
- `http://127.0.0.1:8000/healthz` returns `{"status":"ok","db":"ok"}`.
- `https://localhost/login` returns `200` or `302`.
- `sixtyops.service` is active when `systemd` is present.

Confirm these items with the human in the browser:

- The header shows the admin username with the `admin` role badge.
- The first device appears in the device table within about 60 seconds with model, signal dBm, and a recent `last_seen` timestamp.
- **Settings > Updates** checks for updates without error.
- The off-host backup contains `data/sixtyops.db`, `data/.encryption_key`, and `firmware/`.

For the remaining smoke checks (config compliance poll, test notification, and audit log), follow [post-deploy-checklist.md](post-deploy-checklist.md). Do not pass an admin password on the command line when checking `/api/audit-log`; check from an authenticated browser session or pass credentials outside the command line.

## Recovery and uninstall

### Check logs

Read container logs from `/opt/sixtyops` ([troubleshooting-logs.md](troubleshooting-logs.md)):

```bash
cd /opt/sixtyops
docker compose -f docker-compose.yml -f docker-compose.standalone.yml logs sixtyops-mgmt --tail=200
docker compose -f docker-compose.yml -f docker-compose.standalone.yml logs nginx --tail=200
docker compose -f docker-compose.yml -f docker-compose.standalone.yml logs certbot --tail=50
```

See [troubleshooting.md](troubleshooting.md) for device, update job, and certificate failures.

### Recover startup or database errors

If `sixtyops-mgmt` fails to start after an update, restart it first with human approval ([migration-recovery.md](migration-recovery.md)):

```bash
cd /opt/sixtyops
docker compose -f docker-compose.yml -f docker-compose.standalone.yml restart sixtyops-mgmt
```

If startup still fails on database errors, restore `/opt/sixtyops/data` from backup with human approval:

1. Stop `sixtyops-mgmt`: `docker compose -f docker-compose.yml -f docker-compose.standalone.yml stop sixtyops-mgmt`
2. Move the broken `/opt/sixtyops/data` directory aside and copy the backed-up `data` directory (including `.encryption_key`) into `/opt/sixtyops/data`.
3. Confirm ownership is `1500:1500` and mode is `0700` on `/opt/sixtyops/data`.
4. Start `sixtyops-mgmt`: `docker compose -f docker-compose.yml -f docker-compose.standalone.yml up -d sixtyops-mgmt`

No automated rollback script ships in `scripts/` for `install.sh` installs. An automated rollback path is unknown. For pinned container image deployments, restore the renamed previous container as documented in [deployment.md](deployment.md).

### Uninstall

No uninstall script ships in `scripts/`. Get human approval before each step:

1. Confirm off-host backups of `/opt/sixtyops/data` and `/opt/sixtyops/firmware` exist if the human wants to keep data.
2. Stop and remove containers:

```bash
cd /opt/sixtyops
docker compose -f docker-compose.yml -f docker-compose.standalone.yml down
```

3. If `sixtyops.service` exists, disable and remove it:

```bash
sudo systemctl disable --now sixtyops.service
sudo rm -f /etc/systemd/system/sixtyops.service
sudo systemctl daemon-reload
```

4. Remove the install directory only after the human confirms backups:

```bash
sudo rm -rf /opt/sixtyops
```

Leave Docker and `git` installed unless the human asks to remove them.
