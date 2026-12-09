# Tachyon config backup API

Sign in to read config history. Admins and operators can start a backup. Send
the Manager origin with each POST.

- POST `/api/configs/{ip}/poll` with `{"operation_id":"example-1"}`. Use 1 to
  64 ASCII letters, digits, hyphens, or underscores. A finished backup returns
  `success`, `changed`, `id`, and `config_hash`. Manager returns 409 until the
  device has a verified certificate, serial, and credential.
- If the operation is active, Manager returns 202 and a `status_url`. Read
  that URL with the same account. If a reply is lost or the operation stalls,
  retry the POST with the same operation ID. If the site is busy or backup
  workers are full, Manager returns 503. Retry the same operation later.
- GET `/api/configs/{ip}` returns newest-first metadata in `history`. Use
  `limit` (default 20, maximum 500) and `offset` (default 0).
- GET `/api/configs/{ip}/latest` or `/api/configs/{ip}/snapshot/{id}`
  returns the scrubbed `config_json` with its metadata. Capture times use UTC
  Unix milliseconds. The snapshot must belong to the device at the given IP.

An unchanged export keeps the previous snapshot ID and capture time. A failed
export keeps the last successful snapshot. Pin approval and verified device
identity depend on [#1144](https://github.com/sixtyops/manager/issues/1144).
