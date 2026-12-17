# Deployment

Manager runs on Linux with Docker Engine and Docker Compose. Run the installer on a fresh server:

```sh
curl -fsSL https://raw.githubusercontent.com/sixtyops/manager/main/scripts/install.sh | sudo bash
```

Manager listens on `127.0.0.1:8000`. Configure a host reverse proxy to terminate HTTPS and forward requests and WebSocket upgrades to that address. Set `MANAGER_PUBLIC_ORIGIN` to the public HTTPS origin.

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
