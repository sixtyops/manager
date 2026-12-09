CREATE TABLE config_stop (
    singleton INTEGER PRIMARY KEY CHECK (singleton = 1),
    actor TEXT,
    reason TEXT,
    stopped_at INTEGER,
    CHECK (
        (actor IS NULL AND reason IS NULL AND stopped_at IS NULL)
        OR (actor IS NOT NULL AND reason IS NOT NULL AND stopped_at IS NOT NULL)
    )
) STRICT;

INSERT INTO config_stop (singleton) VALUES (1);

CREATE TABLE config_job_admission (
    job_id INTEGER PRIMARY KEY REFERENCES queue_jobs (id),
    actor_id INTEGER NOT NULL,
    actor TEXT NOT NULL,
    request_id TEXT NOT NULL,
    key_digest BLOB,
    intent_digest BLOB NOT NULL,
    intent_json TEXT NOT NULL CHECK (json_valid(intent_json)),
    target_ids TEXT NOT NULL CHECK (json_valid(target_ids)),
    claim_window_start_date TEXT,
    claim_window_cutoff_at INTEGER,
    dispatch_target_id INTEGER,
    dispatch_audit_id INTEGER REFERENCES audit_events (id),
    dispatch_window_start_date TEXT,
    dispatch_window_cutoff_at INTEGER,
    CHECK ((claim_window_start_date IS NULL) = (claim_window_cutoff_at IS NULL)),
    CHECK ((dispatch_target_id IS NULL) = (dispatch_audit_id IS NULL)),
    CHECK ((dispatch_window_start_date IS NULL) = (dispatch_audit_id IS NULL)),
    CHECK ((dispatch_window_cutoff_at IS NULL) = (dispatch_audit_id IS NULL)),
    UNIQUE (actor_id, key_digest)
) STRICT;

CREATE TABLE config_failure_holds (
    id INTEGER PRIMARY KEY,
    window_start_date TEXT NOT NULL UNIQUE,
    window_cutoff_at INTEGER NOT NULL,
    job_id INTEGER NOT NULL REFERENCES config_job_admission (job_id),
    device_id INTEGER NOT NULL,
    failed_at INTEGER NOT NULL,
    failure_code TEXT NOT NULL CHECK (failure_code IN ('attempt_failed')),
    resolved_at INTEGER
) STRICT;

CREATE INDEX config_failure_holds_pending ON config_failure_holds (id)
    WHERE resolved_at IS NULL;
