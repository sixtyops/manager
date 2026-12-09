# Rust inventory API

Sign in to list inventory. Admins and operators can change inventory. Send
the Manager origin with each request that changes inventory.

- List sites with `GET /api/sites`. Create a site with `POST /api/sites`.
  Send `name` and optional `location`, `latitude`, and `longitude`. Manager
  returns `id` and `name`. Edit fields with `PUT /api/sites/{id}`. Omitted
  fields keep their saved values. Delete a site with `DELETE /api/sites/{id}`.
- List devices with `GET /api/aps`, `GET /api/cpes`, or `GET /api/switches`.
  Each list uses the matching response key. Filter a device list by `site_id`.
- Register a device with `POST /api/devices`. Send `ip`, `site_id`, `vendor`,
  `model`, `role` (`ap` or `cpe`), `username`, and `password`. Send
  `parent_device_id` for a CPE. Manager returns `id` and the normalized `ip`.
  Switch registration requires a later slice.
- Edit device fields with `PUT /api/devices/{id}`. Send the full device
  fields. Omit both credential fields to keep the saved version. Supply both
  fields to stage a new version. Delete a device with `DELETE /api/devices/{id}`.
  Manager keeps encrypted secret versions in the secret store.
- Use JSON or form fields for writes with a body. Edits and deletes return
  `{"success": true}`. A repeated delete succeeds. Move or remove dependent
  records before you delete their site or parent AP.

Lists return records in ID order. Use `limit` (default 100, range 1 to 500)
and `offset` (default 0) to select a page. After an uncertain device edit,
read back the record in its inventory list by ID before you retry.

Verify the recovery key before you add or change credentials. Manager saves
the pending secret version, device record, and audit entry in one transaction.
The poll worker reads a device after its inventory change commits.

## Tachyon polling and trust

Register a Tachyon AP with `POST /api/aps`. Send `ip`, `site_id`,
`model`, `username`, and `password`. An admin can supply
`fingerprint` as the 64 hexadecimal digits of the device certificate's
SHA-256 digest. Manager returns `id` and `ip`. HTTP 200 means the first
poll result is saved. HTTP 202 means the result is pending.

Read `GET /api/aps` for `status`, `last_seen_at`, `last_seen` (UTC in
ISO 8601 format), `last_error`, `verified_serial`, and `firmware_version`.
Manager keeps the last good firmware and time after a failed poll.

If the device has a `pending_fingerprint`, verify it against a trusted
source. An admin can approve it with `POST /api/devices/{id}/trust`.
Send the verified `fingerprint`. HTTP 204 means Manager saved the
approval. HTTP 409 means the supplied fingerprint is no longer pending
for that device. Manager pauses authenticated reads while trust is pending.

## Topology and status

With a Manager session, read all sites and their APs with
`GET /api/topology`. Each AP has a `cpes` list. A CPE whose AP is in another
site appears in its site's `unlinked_cpes` list. Use the same device ID across
inventory and topology.

Inventory and topology report `online`, `offline`, or `unknown`.
`last_seen_at` is the UTC Unix second of the last successful observation.
It is null until Manager reaches the device. Status becomes `unknown` 180
seconds after the last observation. Manager retains the last successful time.

### Topology WebSocket

Connect to `GET /ws` with an active session cookie. A browser must send
Manager's public origin. Manager returns 403 for a foreign origin or inactive
session. Manager allows up to 32 concurrent subscriptions.

The first `topology_update` carries the same topology as `GET /api/topology`.
Site changes send another full snapshot. A device inventory change sends
`topology.changed` with `device_id`, `parent_id`, `site_id`, and UTC `at`.
Removal sets both `parent_id` and `site_id` to null. A status change sends
`status.changed` with `device_id`, `status`, `last_seen_at`, and UTC `at`.

Manager coalesces pending revisions and closes a connection after more than
30 seconds of continuous delivery lag. Reconnect for a fresh snapshot.
Signing out or reaching session expiry ends delivery.
