ALTER TABLE devices ADD COLUMN verified_serial TEXT;
ALTER TABLE devices ADD COLUMN firmware_version TEXT;
ALTER TABLE devices ADD COLUMN last_error TEXT;
ALTER TABLE devices ADD COLUMN pinned_fingerprint BLOB CHECK (length(pinned_fingerprint) = 32);
ALTER TABLE devices ADD COLUMN pin_approved_by TEXT;
ALTER TABLE devices ADD COLUMN pin_approved_at INTEGER;
ALTER TABLE devices ADD COLUMN last_poll_operation_key TEXT;
