CREATE TABLE config_snapshots (
    id INTEGER PRIMARY KEY AUTOINCREMENT CHECK (id > 0),
    device_id INTEGER NOT NULL REFERENCES devices(id) ON DELETE CASCADE,
    captured_at INTEGER NOT NULL,
    schema_version INTEGER NOT NULL CHECK (schema_version = 1),
    config_hash TEXT NOT NULL CHECK (length(config_hash) = 64),
    generation INTEGER NOT NULL CHECK (generation > 0),
    ciphertext TEXT NOT NULL
) STRICT;

CREATE INDEX config_snapshots_history ON config_snapshots (device_id, id DESC);

CREATE TABLE config_backup_status (
    device_id INTEGER PRIMARY KEY REFERENCES devices(id) ON DELETE CASCADE,
    last_success_at INTEGER NOT NULL
) STRICT;
