CREATE TABLE firmware_attempts (
    id INTEGER PRIMARY KEY,
    device_id INTEGER NOT NULL,
    artifact_sha256 TEXT NOT NULL REFERENCES firmware_artifacts(sha256),
    model TEXT NOT NULL,
    starting_version TEXT NOT NULL,
    target_version TEXT NOT NULL,
    state TEXT NOT NULL CHECK (state IN ('eligible','staging','staged','activating','rebooting','reconnecting','verifying','succeeded','failed','held')),
    outcome TEXT,
    created_at TEXT NOT NULL DEFAULT (strftime('%Y-%m-%dT%H:%M:%fZ','now')),
    updated_at TEXT NOT NULL DEFAULT (strftime('%Y-%m-%dT%H:%M:%fZ','now'))
);
CREATE UNIQUE INDEX firmware_attempts_one_active_device
ON firmware_attempts(device_id) WHERE state NOT IN ('succeeded','failed');
