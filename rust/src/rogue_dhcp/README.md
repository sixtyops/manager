# Rogue DHCP detection — state, write boundaries, failure rules

Slice B8j (#1212). This note is the contract the code in `mod.rs` implements.
It reports verified rogue-DHCP evidence. It never changes a device.

## States

Per device, the latest episode row in `rogue_dhcp_incidents` defines the state.
No row means `Unknown`.

| From | Evidence | To | Alert |
| --- | --- | --- | --- |
| any | `Missing` (no/unverified observation) | unchanged | none |
| `Unknown`/`Clear` | `Clear` (confirming) | `Clear` | none |
| `Unknown`/`Clear`/`Cleared` | `Rogue` | `Detected` | one `rogue_dhcp.detected` |
| `Detected` | `Rogue` | `Detected` | none (deduplicated) |
| `Detected` | `Clear` (confirming) | `Cleared` | one `rogue_dhcp.cleared` |
| `Cleared` | `Clear` | `Cleared` | none |
| any | `Missing` | unchanged | none |

Missing evidence never creates, detects, or clears. Only a confirming
`Clear` observation clears a detection; absence of evidence does not.

## Write boundaries

- The only writes are to Manager's own SQLite database: the
  `rogue_dhcp_incidents` row and an `audit_events` alert row in the same
  `BEGIN IMMEDIATE` transaction.
- This module imports no device client, queue, executor, or write gate.
  There is no device-write path to call. Audit detail records
  `"write_performed": false`.
- The alert follows the backup-alert pattern on main
  (`snapshots/backup/alert.rs`): the incident is claimed (persisted and
  deduplicated) inside the transaction before the alert is observable, and
  a `tracing::error!` with `name: "rogue_dhcp.detected"` is emitted after
  commit. The backup Slack sender is private to that module and hardcodes
  backup text, so it is not reused here; the durable audit row keyed by
  operation key is the alert read surface. Wiring a Slack send is left to
  the integrator and must reuse the claimed incident id, not re-derive it.

## Deduplication and retry

- `operation_key` is the incident identity (`UNIQUE`). Re-observing the
  same operation key returns the existing incident and emits no new alert.
- A rogue observation with a new key while an incident is `Detected`
  deduplicates onto the active incident: `evidence_count` rises, no new
  incident and no new alert. A partial unique index enforces one active
  incident per device.
- After a lost commit, the caller reads `read_incident_by_operation_key`
  before retrying. A retried clear is deduplicated by its audit
  `request_id`. A retried rogue key never resurrects a `Cleared` incident.
- Unknown device or site is rejected before any insert. Invalid keys
  (empty, over 128 bytes) are rejected. Database errors roll the whole
  transaction back, so an incident and its alert commit or neither does.

## Why migration 0025

`audit_events` has no uniqueness on the operation key and no current-state
row, and `config_backup_alerts` is keyed by backup failure state. Neither
can hold one-active-incident-per-device with retry-by-key semantics, so
`0025_rogue_dhcp.sql` adds the episode table. No vendor support is
advertised: evidence must arrive already verified by the caller (B8b);
this module only records and deduplicates it.
