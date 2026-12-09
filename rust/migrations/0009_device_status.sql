ALTER TABLE devices ADD COLUMN measured_status TEXT CHECK (measured_status IN ('online', 'offline'));
ALTER TABLE devices ADD COLUMN observed_at INTEGER;
ALTER TABLE devices ADD COLUMN last_seen_at INTEGER;

CREATE VIEW inventory_device_state AS
SELECT id, ip, site_id, vendor, model, role, parent_device_id, last_seen_at,
       observed_at + 180 AS expires_at,
       CASE WHEN unixepoch() < observed_at + 180 THEN measured_status
            ELSE 'unknown' END AS status
FROM devices;
