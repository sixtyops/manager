ALTER TABLE config_job_admission ADD COLUMN cancelled_at INTEGER;
ALTER TABLE config_job_admission ADD COLUMN claim_window_ordinal INTEGER
    CHECK (claim_window_ordinal > 0);

CREATE TABLE config_write_attempts (
    id INTEGER PRIMARY KEY REFERENCES audit_events (id),
    job_id INTEGER NOT NULL REFERENCES config_job_admission (job_id),
    target_id INTEGER NOT NULL,
    ap_id INTEGER,
    lease_generation INTEGER CHECK (lease_generation > 0),
    intent_digest BLOB NOT NULL,
    started_at INTEGER NOT NULL,
    finished_at INTEGER,
    outcome TEXT CHECK (outcome IN ('succeeded', 'failed', 'no_effect')),
    CHECK ((finished_at IS NULL) = (outcome IS NULL))
) STRICT;

-- Legacy markers did not record the AP or lease generation at dispatch.
INSERT INTO config_write_attempts (id, job_id, target_id, intent_digest, started_at)
SELECT a.dispatch_audit_id, a.job_id, a.dispatch_target_id, a.intent_digest, e.at * 1000
FROM config_job_admission a LEFT JOIN audit_events e ON e.id = a.dispatch_audit_id
WHERE a.dispatch_audit_id IS NOT NULL;

CREATE UNIQUE INDEX config_write_attempts_active_ap ON config_write_attempts (ap_id)
    WHERE outcome IS NULL;
CREATE INDEX config_write_attempts_active_target ON config_write_attempts (target_id)
    WHERE outcome IS NULL;
CREATE INDEX config_write_attempts_job ON config_write_attempts (job_id, id);

-- Old markers can reserve the same target. Preserve them all for recovery.
CREATE TRIGGER config_write_attempts_reserve_target BEFORE INSERT ON config_write_attempts
WHEN NEW.outcome IS NULL AND EXISTS (
    SELECT 1 FROM config_write_attempts WHERE target_id = NEW.target_id AND outcome IS NULL
)
BEGIN
    SELECT RAISE(ABORT, 'Target already has an unresolved write attempt');
END;
