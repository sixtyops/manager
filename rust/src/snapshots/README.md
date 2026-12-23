# Config snapshot history

Sign in as an admin, operator, or viewer to read config snapshot history.

- GET `/api/configs/{ip}` returns metadata in `history`, newest first. Use
  `limit` (default 20, maximum 500) and `offset` (default 0).
- GET `/api/configs/{ip}/latest` returns the latest stored snapshot.
- GET `/api/configs/{ip}/download` downloads the latest scrubbed config as
  readable, deterministically sorted JSON named `<site>--<device>.json`.
  Pass `?snapshot_id={id}` to download a specific version.
- GET `/api/configs/export` downloads a `fleet-configs.zip` archive containing
  the latest scrubbed config for every device with a backup, stored at
  `<site>/<device>.json`.
- GET `/api/configs/{ip}/snapshot/{id}` returns the specified stored snapshot.
- GET `/api/configs/{ip}/diff?a={id}&b={id}` compares two stored versions of
  the device. It returns metadata in `config_a` and `config_b`, plus
  `diff_lines` and `identical`. Each changed line identifies a field by its
  JSON pointer. Secret changes show field paths only.

Snapshot details include scrubbed `config_json`. Capture times use UTC Unix
milliseconds. Manager returns 404 if the device has no matching snapshot.

Each successful backup keeps the newest 50 versions. Older versions remain
while an attempt or a stored backup result links to them. The queue removes
expired results when it processes a backup claim.

## Daily backup

Manager starts daily backups for backup-capable devices (Tachyon, Cambium ePMP,
and Ubiquiti Wave, per `supports_backup` in `rust/src/devices/registry.rs`) with
verified credentials, serial numbers, and approved certificates. The first
backup becomes due one hour after certificate approval. A successful manual
backup also satisfies the daily schedule. Manager keeps the last good version
if a backup fails.

Scheduled backups use the same four worker slots as manual backups. Health
polls have separate workers. The queue prevents simultaneous reads of a device
and enforces the site lease.

## Manual backup

An admin or operator can POST `/api/configs/{ip}/poll` with an
`Idempotency-Key` header and an empty body. The key must contain 1 to 64 ASCII
letters, digits, hyphens, or underscores. Manager scopes it to the signed-in
user and the device.

Manager returns 200 with the stored result when a POST repeats a completed
operation. For new or pending work it returns 202 with a `status_url` and
`Location` header. GET that URL
with the same account. It returns 202 while the read runs and 200 with
`success` when it finishes. A successful result includes `id`, `changed`,
and `config_hash`. A failed read returns a safe `code` and keeps the previous
snapshot. An expired claim returns 409. Retry the POST with the same key.
A busy device or worker returns 503. Completed results can be replayed for
24 hours.

An admin can POST `/api/devices/{id}/pin-approval` with JSON
`{"fingerprint":"<64 hexadecimal SHA-256 digits>"}` after checking the
device certificate. Manager returns 204 and records an audit event when the
value matches the pending fingerprint. A mismatch returns 409. Backup also
requires a verified serial and credential. Manager returns 409 until the
device meets these requirements.
