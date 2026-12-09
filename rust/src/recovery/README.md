# Recovery setup and encrypted export

## Key points

Manager must verify the saved recovery key before it accepts secrets. Manager
keeps the service copy in a private directory outside the export directory.
A backup contains ciphertext and the authenticated keyring.

## Detail

Manager uses the migrated connection pool and two private directories.
It uses the configured key directory and appends `.backups` to the database path.
Exclude the key directory from installation backups. Manager checks the
committed key slot at startup. A missing or invalid slot blocks startup.

Setup creates a new key slot and syncs the file and directory before SQLite
selects the slot. Setup returns the recovery key once. An explicit reset can
replace an unverified setup if its reply was lost. Read status before retrying
a setup with an uncertain outcome. A wrong verification key leaves the store
as it was. Verification and its audit event commit together.

A secret starts as pending. An internal device operation can read a pending
version for proof. After proof, one transaction verifies that version and
retires the previous verified version. Normal device use reads the verified
version. Public responses can return the ID and version.

Export writes a private SQLite snapshot. It syncs the snapshot and directory
before it records the backup ID and audit event in SQLite. Download looks up
the committed ID. Retry export with the same operation ID to read back the
result.

All recovery calls require an administrator session. Write requests require the
Manager origin. Responses use `Cache-Control: no-store`.

| Call | Request fields | Success |
| --- | --- | --- |
| `GET /api/recovery/status` | | 200 with `status` |
| `POST /api/recovery/setup` | Optional `reset_unverified` | 201 with `recovery_key` |
| `POST /api/recovery/verify` | `recovery_key` | 200 with `status` |
| `POST /api/secrets` | `name`, `value` | 201 with `secret_id` and pending `version` |
| `POST /api/backups` | Optional positive `operation_id` | 201 with `backup_id` |
| `GET /api/backups/{id}/download` | | 200 with the SQLite file |

Supply an operation ID before the first export request if you need to retry
after losing the response. Manager generates an ID when the request omits it.
Verification and export use the authentication audit path to record the
administrator, request ID, and generation or backup ID. They keep recovery
keys and secret values out of audit rows.

Fernet 0.2.2 uses MPL-2.0. The crate supplies MultiFernet with RustCrypto for
the static build. When distributing the binary, provide the crate source and
its license notice. OpenBao/Vault and scoped AppRole rotation remain a
follow-on. See [#1089](https://github.com/sixtyops/manager/issues/1089).

## Online rotation

**Key points.** Rotate the data key while Manager serves secret reads. Use
the installation's saved recovery key to open backups from any generation.

**Detail.** `POST /api/recovery/rotate` accepts a positive `operation_id`.
Manager generates an ID if you omit it. It returns 200 with `status` set to
`complete`, the `operation_id`, and the committed `generation`. After a
lost response, retry with the same operation ID to read its result. Operation
IDs are shared by administrators on the installation. The recovery status
includes the latest committed `rotation_operation_id`.

Manager wraps the new data key with the saved recovery key and reuses its
service key slot. Manager re-encrypts pending, verified, and retired secret
versions. SQLite commits the ciphertext, wrapped keyring, result, and audit
event together. Secret reads use the last committed generation during the
rewrite. After restart, Manager uses the committed generation.

## Backup validation

**Key points.** Validate an encrypted Manager export with its saved recovery
key. Validation leaves the live store unchanged.

**Detail.** Send `POST /api/backups` with `multipart/form-data` and one file
field named `backup`. Manager returns 201 with `backup_id`. The request limit
is 64 MiB, including the multipart envelope. Manager returns 413 if the
request exceeds the limit, 408 if the upload exceeds 60 seconds, and 415
for an unsupported request media type.
The JSON export request still uses `POST /api/backups`.

Manager keeps the newest upload in private staging until the next successful
upload or restart. Use the staged backup ID or a local export ID in
`POST /api/recovery/restore/validate`. Send JSON with `backup_id` and
`recovery_key`. A valid backup returns 200 with `status: "validated"`,
`backup_id`, and `generation`. Manager returns 409 when another upload or
validation is active.

Manager checks each schema object against the backup's declared migrations.
It checks SQLite integrity and foreign keys. The backup must have an enabled
administrator with a valid username and a supported password hash. Manager
authenticates the keyring, every secret version, and every config snapshot.
A missing key, wrong key, or invalid backup returns 400. The rejection trace
contains the backup ID.

## Restore activation

**Key points.** Export the current installation before you restore a backup.
Sign in with an administrator account from the backup after activation.

**Detail.** Send `POST /api/recovery/restore` with the `backup_id`,
`recovery_key`, and an optional positive `operation_id`. Manager generates
an operation ID if you omit it. Manager validates the backup again before
it replaces live data. A valid restore returns 200 with `status: "complete"`,
`operation_id`, `backup_id`, and `generation`. After a lost response, sign in
again and check `last_restore` in `GET /api/recovery/status`. Use the same
operation ID and current saved key to read the result again.

Manager drains active HTTP writes before activation. New writes wait and
check authorization when the gate opens. After admission, Manager allows
30 seconds to receive the body of a write request. Backup uploads use
their own deadline. An expired request returns 408 and releases the gate.
One transaction replaces settings, users, sites, devices, secret versions,
standard assignments, AP groups, group memberships, config snapshots, and
config backup status. An older backup without one of these tables restores
an empty set for that table.

Manager revokes all sessions, clears jobs and leases, and appends one event
to the live audit history. Restore clears the last device observation and
last-seen time. A device shows an unknown status until a new observation.
Manager syncs the new key slot before SQLite commits. A failed transaction
preserves the live store. On restart, Manager opens the slot SQLite selected.

A missing key, wrong key, or invalid backup returns 400 and preserves live
data and sessions. Manager records `recovery.restore_rejected` in a separate
transaction with the administrator, request ID, and backup ID.
