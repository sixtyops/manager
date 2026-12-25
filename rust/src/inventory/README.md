# Rust inventory API

Sign in to list inventory. Admins and operators can change inventory. Send
the Manager origin with each request that changes inventory.

- List sites with `GET /api/sites`. Create a site with `POST /api/sites`.
  Send `name` and optional `location`, `latitude`, and `longitude`. Manager
  returns `id` and `name`. Edit fields with `PUT /api/sites/{id}`. Omitted
  fields keep their saved values. Delete a site with `DELETE /api/sites/{id}`.
- List devices with `GET /api/aps`, `GET /api/cpes`, or `GET /api/switches`.
  Each list uses the matching response key. Filter a device list by `site_id`.
- Register a device with `POST /api/devices`. Send `ip`, `username`, and
  `password`. Manager returns `id` and the normalized `ip`. The API also
  accepts `site_id`, `vendor`, `model`, and `role` (`ap`, `cpe`, `router`, or
  `switch`). Only a CPE requires and accepts `parent_device_id`. Router
  inventory cannot use a radio reader, backup job, or write permit.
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
Manager does not contact the device during inventory changes.

## Topology and status

With a Manager session, read all sites and their APs with
`GET /api/topology`. Each AP has a `cpes` list. A CPE whose AP is in another
site appears in its site's `unlinked_cpes` list. Use the same device ID across
inventory and topology. Each site lists its routers in `routers` and its
switches in `switches`. The response includes `total_routers` and
`total_switches` across all sites.

Inventory and topology report `online`, `offline`, or `unknown`.
`last_seen_at` is the UTC Unix second of the last successful observation.
It is null until Manager reaches the device. Status becomes `unknown` 180
seconds after the last observation. Manager retains the last successful time.

Changing the registered IP address, vendor, model, or role clears the device's
saved status and both pins. An SSH MikroTik router that changes only its
address keeps SSH and its verified serial. Manager requires approval of
the host key at the new address before login and checks the serial on the
next read. Other replacements reset the transport and verified identity.
Vendor and model comparisons ignore ASCII case. Site, parent, and credential
changes keep the verified identity and pin. Each edit invalidates an
in-flight observation.

### Discovery and trust

Add Radio probes TLS on port 443 without sending HTTP. If that endpoint
is unavailable, Manager checks for a RouterOS SSH host key on port 22.
A certificate validation failure stops the probe. No device credentials
leave Manager before an administrator approves the fingerprint.

The probe returns `ip`, `pin_transport`, `port` and `fingerprint`. Send the
first three fields as `approved_endpoint` alongside `approved_fingerprint`
on create, or alongside `fingerprint` on pending approval. The address
must match the device. The transport fixes the port. Legacy requests
that omit the endpoint can approve only TLS on port 443.

Manager saves `devices.pin_transport`, the SHA-256 fingerprint and the
audit row in one transaction. A changed certificate or host key clears
the approval. A pending key stays on the same transport. Restore also
retains the transport and requires fresh approval. Pre-37 backups contain
TLS pins only.

HTTPS discovery uses one deadline. A missing public radio endpoint
(HTTP 404) allows the next radio probe. If both public radio paths are
absent, the pinned Tachyon status endpoint can challenge Manager to log
in. A failed login, redirect or changed certificate stops discovery.
Ambiguous devices stay on hold.

`devices.verified_serial` stores the serial from an authenticated read.
Manager saves the serial only while the poll claim and device snapshot
are current. A failed read retains the last verified serial. A config
backup claim requires both the approved pin and the verified serial.

Use the Queue instance created at bootstrap for the poll worker. The
worker shares this instance with the other queue users so they enforce
the same site leases.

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
