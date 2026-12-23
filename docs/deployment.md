# Deployment

Manager runs on Linux with Docker Engine and Docker Compose. Run the installer on a fresh server:

```sh
curl -fsSL https://raw.githubusercontent.com/sixtyops/manager/main/scripts/install.sh | sudo bash
```

Manager listens on `127.0.0.1:8000`. Configure a host reverse proxy to terminate HTTPS and forward requests and WebSocket upgrades to that address. Set `MANAGER_PUBLIC_ORIGIN` to the public HTTPS origin.

## Runtime configuration

Manager loads defaults, optional TOML (`MANAGER_CONFIG`), and `MANAGER_*` environment overrides in that order (see `rust/src/config/mod.rs` and `docker-compose.yml`).

| Variable | Default | Purpose |
| --- | --- | --- |
| `MANAGER_PUBLIC_ORIGIN` | unset | Public HTTPS origin behind the reverse proxy (enables `Secure` session cookies and origin checks). |
| `MANAGER_HOST` / `MANAGER_PORT` | `127.0.0.1` / `8000` | Loopback HTTP bind address. Non-loopback plain HTTP bind is rejected. |
| `MANAGER_DB_PATH` / `MANAGER_KEY_DIR` | `data/manager.db` / `keys` | SQLite database path and separate private key directory (in Docker Compose: `/app/keys`). |
| `MANAGER_CONFIG` | unset | Optional path to a Manager TOML configuration file. |
| `MANAGER_ARMING_ATTESTATION_ROOTS_PEM` | unset | Path to a PEM file of trusted FIDO2 attestation root certificates for hardware-key arming. |
| `MANAGER_FIRMWARE_WORKER_ENABLED` | `false` | Enable the scheduled firmware rollout worker. Requires a valid `MANAGER_AUDIT_SYSLOG_ADDR`. |
| `MANAGER_AUDIT_SYSLOG_ADDR` | unset | Off-box RFC 5424 audit syslog target (`host:port`). Required at startup when `MANAGER_FIRMWARE_WORKER_ENABLED=true`. |
| `MANAGER_CONFIG_WORKER_ENABLED` | `false` | Enable the configuration worker. |

On first run at `/setup`, create a **named human administrator** account. Do not set `MANAGER_ALLOW_GENERIC_ADMIN_SETUP=1` in production; Manager rejects generic names (`admin`, `root`, `operator`, etc.) by default.

## Required controls for internet-facing HTTPS

1. Keep the backend on loopback. For setup and sign-in, Manager accepts
   exactly one `X-Forwarded-For` header with one client IP from a loopback
   peer. Replace client-supplied values to prevent spoofing the login rate
   limit. Appending addresses creates a chain that Manager rejects.
   - In internet-facing nginx, use `proxy_set_header X-Forwarded-For $remote_addr;`.
     Never use `$proxy_add_x_forwarded_for`.
   - In Caddy, use `header_up X-Forwarded-For {client_ip}` in `reverse_proxy`.
     If another proxy fronts Caddy, limit [`trusted_proxies`](https://caddyserver.com/docs/caddyfile/options#trusted-proxies)
     to its addresses and enable `trusted_proxies_strict` for appended chains.
2. Bound slow requests and concurrent connections. In nginx, set
   `client_header_timeout` and `client_body_timeout`. Define a per-IP
   `limit_conn_zone` in `http` and apply `limit_conn` in the server block.
3. Allow `/healthz` only from loopback or internal monitoring addresses.
   Deny public access at the proxy.
4. Verify that `MANAGER_ALLOW_DEV_BENCH_KEY` is absent from the production
   service environment.

## Recovery and releases

Preserve the `data/` and `keys/` directories under the install directory. Use the recovery procedure in the [disaster recovery design](design/1261-manager-dr.md) to plan off-host backups.

Use the [release SOP](release-sop.md) for release gates and publication.
