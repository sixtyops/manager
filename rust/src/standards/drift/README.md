# Standards drift policy

States per managed field: `compliant`, `drift`, `unknown` (each with
expected source level/id and revision). Safe+proven drift moves
`drift -> queued_next_window -> fixed_next_window | held`.
Non-safe/unknown classes stay `held` for approval. Stale plan (newer
revision) is invalidated and replanned, never applied.

Write boundary: this module never calls a device API directly; staged config
writes run through the common executor (`rust/src/executor/`). No window => no
write. Uncertain writes must reconcile; incomplete proof holds.

Fail closed: missing/stale/unverified observation => `unknown`, no
queue. Unmanaged fields are ignored (zero writes). Only baseline
`ntp`/`syslog`/`snmp` fields with proven Safe capability queue.
Secret expected values compare by reference id+version only; a plain
observed value is `unknown`, never compared as a secret.
