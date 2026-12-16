# Deployment

Manager runs on Linux with Docker Engine and Docker Compose. Run the installer on a fresh server:

```sh
curl -fsSL https://raw.githubusercontent.com/sixtyops/manager/main/scripts/install.sh | sudo bash
```

Manager listens on `127.0.0.1:8000`. Configure a host reverse proxy to terminate HTTPS and forward requests and WebSocket upgrades to that address. Set `MANAGER_PUBLIC_ORIGIN` to the public HTTPS origin.

Preserve the `data/` and `keys/` directories under the install directory. Use the recovery procedure in the [disaster recovery design](design/1261-manager-dr.md) to plan off-host backups.

Use the [release SOP](release-sop.md) for release gates and publication.

## Compose upgrade and rollback

Restore the old image with its pre-upgrade `data` and `keys` directories.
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
   `tar --numeric-owner -czpf "$backup" data keys`.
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

1. Run `docker compose stop "$service"`. Move both `data` and `keys` to a
   separate private directory. Keep them.
2. From their original parent directory, run
   `tar --numeric-owner -xzpf "$backup"`. Verify ownership and permissions.
3. Set the Compose service image to the saved immutable reference. Run
   `docker compose up -d --force-recreate "$service"`.
4. Wait for the service to become healthy. Check `/healthz` as above.
   Confirm the image ID, migration level and device count match the
   pre-upgrade values.

On 2026-12-15, the [#1515](https://github.com/sixtyops/manager/issues/1515#issuecomment-7742615140)
rehearsal on sixtyops manager dev (which mounts `db` in place of `data`) added migration 42. Rollback took 8 seconds.
The service passed the health check. The image ID, migration level and
device count matched the pre-upgrade values.
