ALTER TABLE devices ADD COLUMN verified_serial TEXT;
ALTER TABLE devices ADD COLUMN firmware_version TEXT;
ALTER TABLE devices ADD COLUMN last_error TEXT;
ALTER TABLE devices ADD COLUMN pinned_fingerprint BLOB CHECK (length(pinned_fingerprint) = 32);
ALTER TABLE devices ADD COLUMN pending_fingerprint BLOB CHECK (length(pending_fingerprint) = 32);
ALTER TABLE devices ADD COLUMN pin_approved_by TEXT;
ALTER TABLE devices ADD COLUMN pin_approved_at INTEGER;
ALTER TABLE devices ADD COLUMN poll_revision INTEGER NOT NULL DEFAULT 0;
ALTER TABLE devices ADD COLUMN next_poll_at INTEGER NOT NULL DEFAULT 0;

CREATE TABLE queue_poll_jobs (
    job_id INTEGER PRIMARY KEY REFERENCES queue_jobs (id) ON DELETE CASCADE,
    device_id INTEGER NOT NULL
) STRICT;

DROP VIEW inventory_device_state;
CREATE VIEW inventory_device_state AS
SELECT id, ip, site_id, vendor, model, role, parent_device_id, last_seen_at,
       observed_at + 180 AS expires_at,
       CASE WHEN unixepoch() < observed_at + 180 THEN measured_status
            ELSE 'unknown' END AS status,
       strftime('%Y-%m-%dT%H:%M:%SZ', last_seen_at, 'unixepoch') AS last_seen,
       verified_serial, firmware_version, last_error,
       NULLIF(lower(hex(pending_fingerprint)), '') AS pending_fingerprint
FROM devices;
