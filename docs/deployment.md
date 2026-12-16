# Deployment

Manager runs on Linux with Docker Engine and Docker Compose. Run the installer on a fresh server:

```sh
curl -fsSL https://raw.githubusercontent.com/sixtyops/manager/main/scripts/install.sh | sudo bash
```

Manager listens on `127.0.0.1:8000`. Configure a host reverse proxy to terminate HTTPS and forward requests and WebSocket upgrades to that address. Set `MANAGER_PUBLIC_ORIGIN` to the public HTTPS origin.

Preserve the `data/` and `keys/` directories under the install directory. Use the recovery procedure in the [disaster recovery design](design/1261-manager-dr.md) to plan off-host backups.

Use the [release SOP](release-sop.md) for release gates and publication.
