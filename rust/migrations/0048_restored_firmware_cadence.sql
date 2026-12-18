CREATE TABLE restored_firmware_successes (
    device_id INTEGER PRIMARY KEY REFERENCES devices(id) ON DELETE CASCADE,
    last_success_at TEXT NOT NULL
) STRICT;

CREATE VIEW firmware_success_times AS
SELECT device_id, updated_at AS last_success_at
FROM firmware_attempts WHERE state = 'succeeded'
UNION ALL
SELECT device_id, last_success_at FROM restored_firmware_successes;
