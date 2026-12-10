ALTER TABLE config_write_attempts ADD COLUMN pre_push_id INTEGER REFERENCES config_snapshots(id) ON DELETE SET NULL;
ALTER TABLE config_write_attempts ADD COLUMN pre_push_at INTEGER;
ALTER TABLE config_write_attempts ADD COLUMN post_push_id INTEGER REFERENCES config_snapshots(id) ON DELETE SET NULL;
ALTER TABLE config_write_attempts ADD COLUMN post_push_at INTEGER;
ALTER TABLE config_write_attempts ADD COLUMN config_proof TEXT;
