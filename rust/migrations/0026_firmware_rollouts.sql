-- B7d serial firmware rollouts. Membership order is frozen at creation;
-- state advances only at the head. One active rollout per window.
CREATE TABLE firmware_rollouts (
    id INTEGER PRIMARY KEY,
    status TEXT NOT NULL CHECK (status IN ('queued', 'running', 'held', 'complete', 'cancelled')),
    window_key TEXT NOT NULL,
    cutoff_utc_ms INTEGER NOT NULL,
    ramp_ordinal INTEGER NOT NULL CHECK (ramp_ordinal > 0),
    held_device_id INTEGER,
    held_reason TEXT,
    resume_key TEXT,
    job_id TEXT NOT NULL,
    created_at TEXT NOT NULL DEFAULT (strftime('%Y-%m-%dT%H:%M:%fZ', 'now')),
    updated_at TEXT NOT NULL DEFAULT (strftime('%Y-%m-%dT%H:%M:%fZ', 'now'))
);
CREATE UNIQUE INDEX firmware_rollouts_one_active_window
ON firmware_rollouts(window_key) WHERE status IN ('queued', 'running', 'held');
CREATE TABLE firmware_rollout_devices (
    rollout_id INTEGER NOT NULL REFERENCES firmware_rollouts(id),
    position INTEGER NOT NULL CHECK (position >= 0),
    device_id INTEGER NOT NULL,
    site_id INTEGER NOT NULL,
    kind TEXT NOT NULL CHECK (kind IN ('cpe', 'ap', 'switch')),
    family TEXT NOT NULL,
    vendor TEXT NOT NULL,
    model TEXT NOT NULL,
    artifact_sha256 TEXT NOT NULL,
    target_version TEXT NOT NULL,
    attempt_id INTEGER REFERENCES firmware_attempts(id),
    status TEXT NOT NULL DEFAULT 'pending'
        CHECK (status IN ('pending', 'in_flight', 'succeeded', 'failed', 'held')),
    PRIMARY KEY (rollout_id, position),
    UNIQUE (rollout_id, device_id)
);
CREATE INDEX firmware_rollout_devices_head
ON firmware_rollout_devices(rollout_id, status, position);
