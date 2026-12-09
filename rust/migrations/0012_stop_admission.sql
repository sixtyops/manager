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
    dispatch_target_id INTEGER,
    dispatch_audit_id INTEGER REFERENCES audit_events (id),
    CHECK ((dispatch_target_id IS NULL) = (dispatch_audit_id IS NULL)),
    UNIQUE (actor_id, key_digest)
) STRICT;
