CREATE TABLE config_backup_alerts (
    device_id INTEGER PRIMARY KEY REFERENCES devices(id) ON DELETE CASCADE,
    failures INTEGER NOT NULL DEFAULT 0 CHECK (failures >= 0),
    alerted INTEGER NOT NULL DEFAULT 0 CHECK (alerted IN (0, 1))
) STRICT;
