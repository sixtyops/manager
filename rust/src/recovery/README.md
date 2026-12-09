# Recovery setup and encrypted export

## Key points

Manager must verify the saved recovery key before it accepts secrets. Manager
keeps the service copy in a private directory outside the export directory.
A backup contains ciphertext and the authenticated keyring.

## Detail

Use one store per service. Pass the migrated Manager connection pool and two
separate service-owned directories to the store. The service key directory
must also be outside any installation-level backup paths. The store checks
the committed key slot at startup. A missing or invalid slot blocks access.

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

B2a provides the admin guard and audit table. Wire that guard before exposing
setup, verification, secret writes, and export over HTTP. Set
`Cache-Control: no-store` on the setup response. Use the audit adapter in the
same transaction as verification or export. The adapter supplies the actor
and request ID. Wire credential use through device adapters. Keep recovery
keys and secret values out of request logs and audit rows.

Fernet 0.2.2 uses MPL-2.0. The crate supplies MultiFernet with RustCrypto for
the static build. When distributing the binary, provide the crate source and
its license notice. OpenBao/Vault and scoped AppRole rotation remain a
follow-on. See [#1089](https://github.com/sixtyops/manager/issues/1089).
