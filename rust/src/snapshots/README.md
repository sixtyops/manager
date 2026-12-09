# Tachyon config snapshot history

Sign in as an admin, operator, or viewer to read config snapshot history.

- GET `/api/configs/{ip}` returns metadata in `history`, newest first. Use
  `limit` (default 20, maximum 500) and `offset` (default 0).
- GET `/api/configs/{ip}/latest` returns the latest stored snapshot.
- GET `/api/configs/{ip}/snapshot/{id}` returns the specified stored snapshot.

Snapshot details include scrubbed `config_json`. Capture times use UTC Unix
milliseconds. Manager returns 404 if the device has no matching snapshot.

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
