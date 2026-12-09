ALTER TABLE devices ADD COLUMN pending_fingerprint BLOB CHECK (length(pending_fingerprint) = 32);
ALTER TABLE devices ADD COLUMN poll_revision INTEGER NOT NULL DEFAULT 0;
ALTER TABLE devices ADD COLUMN next_poll_at INTEGER NOT NULL DEFAULT 0;

CREATE TABLE queue_poll_jobs (
    job_id INTEGER PRIMARY KEY REFERENCES queue_jobs (id) ON DELETE CASCADE,
    device_id INTEGER NOT NULL
) STRICT;
