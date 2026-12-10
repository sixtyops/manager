# B8d drift note (states, write boundaries, failure rules)

States per managed field: `compliant`, `drift`, `unknown` (each with
expected source level/id and revision). Safe+proven drift moves
`drift -> queued_next_window -> fixed_next_window | held`.
Non-safe/unknown classes stay `held` for approval. Stale plan (newer
revision) is invalidated and replanned, never applied.

Write boundary: this module never calls a device API. Eligible Safe
drift is enqueued (one job keyed device+field+revision) and applied
only by the B8c staged runner/common executor (`FixRunner` seam;
production adapter binds `runner::apply_stage`). No window => no write.
Uncertain writes reconcile via the executor; incomplete proof holds.

Fail closed: missing/stale/unverified observation => `unknown`, no
queue. Unmanaged fields are ignored (zero writes). Only baseline
`ntp`/`syslog`/`snmp` fields with proven Safe capability queue.
Secret expected values compare by reference id+version only; a plain
observed value is `unknown`, never compared as a secret.
