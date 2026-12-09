# Recovery setup and encrypted export

## Key points

Manager must verify the saved recovery key before it accepts secrets. Manager
keeps the service copy in a private directory outside the export directory.
A backup contains ciphertext and the authenticated keyring.

## Detail

Manager uses the migrated connection pool and two private directories beside
the database. It appends `.keys` and `.backups` to the database path.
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
result. B6c must check the restore allowlist and reject legacy archives.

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

**Key points.** Request rotation with a positive operation ID. Save the
replacement recovery key from the response. Keep the key for each backup
generation you need to restore.

**Detail.** `POST /api/recovery/rotate` accepts an optional `operation_id`.
Manager generates an ID when omitted, a new recovery key, and a new data key.
It returns 200 with `status` set to `complete`, the `operation_id`, the
committed `generation`, and the new `recovery_key`. Retry as the same
administrator with the same operation ID after a lost response. The recovery
status includes `rotation_operation_id` for the administrator who rotated the
current generation. When a later generation is current, replay returns the
original generation without key material. Use an earlier saved key with
backups from its generation.

Manager re-encrypts pending, verified, and retired secret versions. SQLite
commits the new generation, wrapped keyring, result, and audit event together.
Manager syncs the new key slot before commit. WAL readers can use the old
generation during the rewrite. Manager waits for readers to load the old key
before removing its slot. Restart uses the committed slot and removes any
abandoned slots.

To replace a stored value, submit the same `name` and the new `value` to
`POST /api/secrets`. The response gives the new pending `version`. Supply a
positive `operation_id` and reuse the same administrator, name, and ID to
retry without creating another version. A replacement commits
`secret.rotation_staged` with the secret ID and version. Manager continues
to use the verified version until an internal caller proves the new one.
Key rotation commits `recovery.rotation_completed` with the generation.
