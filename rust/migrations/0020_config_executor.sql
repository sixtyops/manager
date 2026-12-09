ALTER TABLE config_job_admission ADD COLUMN cancelled_at INTEGER;

CREATE TABLE config_write_attempts (
    id INTEGER PRIMARY KEY REFERENCES audit_events (id),
    job_id INTEGER NOT NULL REFERENCES config_job_admission (job_id),
    target_id INTEGER NOT NULL,
    ap_id INTEGER NOT NULL,
    lease_generation INTEGER NOT NULL CHECK (lease_generation > 0),
    intent_digest BLOB NOT NULL,
    started_at INTEGER NOT NULL,
    finished_at INTEGER,
    outcome TEXT CHECK (outcome IN ('succeeded', 'failed', 'no_effect')),
    CHECK ((finished_at IS NULL) = (outcome IS NULL))
) STRICT;

CREATE UNIQUE INDEX config_write_attempts_active_ap ON config_write_attempts (ap_id)
    WHERE outcome IS NULL;
CREATE INDEX config_write_attempts_job ON config_write_attempts (job_id, id);
