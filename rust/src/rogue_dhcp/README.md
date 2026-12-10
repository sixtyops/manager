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

- The only database writes are to Manager's own SQLite database. The
  `rogue_dhcp_incidents` row is claimed in a `BEGIN IMMEDIATE` transaction.
- This module imports no device client, queue, executor, or write gate.
  There is no device-write path to call.
- After commit, the module delivers a newly claimed incident through a local
  alert sink. The tracing sink is temporary; B4e replaces it with the shared
  alert interface. The sink receives the persisted incident id.

## Deduplication and retry

- `operation_key` is the incident identity (`UNIQUE`). Re-observing the
  same operation key returns the existing incident and emits no new alert.
- A rogue observation with a new key while an incident is `Detected`
  deduplicates onto the active incident: `evidence_count` rises, no new
  incident and no new alert. A partial unique index enforces one active
  incident per device.
- After a lost commit, the caller reads `read_incident_by_operation_key`
  before retrying. A retried rogue key never resurrects a `Cleared` incident.
- Unknown device or site is rejected before any insert. Invalid keys
  (empty, over 128 bytes) are rejected. Database errors roll back incident
  state before alert delivery.

## Why migration 0025

`audit_events` has no uniqueness on the operation key and no current-state
row, and `config_backup_alerts` is keyed by backup failure state. Neither
can hold one-active-incident-per-device with retry-by-key semantics, so
`0025_rogue_dhcp.sql` adds the episode table. No vendor support is
advertised: evidence must arrive already verified by the caller (B8b);
this module only records and deduplicates it.
