# Tachyon config snapshot history

Sign in as an admin, operator, or viewer to read config snapshot history.

- GET `/api/configs/{ip}` returns metadata in `history`, newest first. Use
  `limit` (default 20, maximum 500) and `offset` (default 0).
- GET `/api/configs/{ip}/latest` returns the latest stored snapshot.
- GET `/api/configs/{ip}/snapshot/{id}` returns the specified stored snapshot.

Snapshot details include scrubbed `config_json`. Capture times use UTC Unix
milliseconds. Manager returns 404 if the device has no matching snapshot.
