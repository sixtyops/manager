CREATE TABLE queue_jobs (
    id INTEGER PRIMARY KEY,
    operation_key TEXT NOT NULL UNIQUE,
    site_id TEXT NOT NULL,
    state TEXT NOT NULL CHECK (state IN (
        'queued', 'claimed', 'dispatching', 'uncertain', 'done', 'failed', 'held'
    )),
    created_at INTEGER NOT NULL,
    updated_at INTEGER NOT NULL
) STRICT;

CREATE INDEX queue_jobs_pending ON queue_jobs (site_id, id)
    WHERE state IN ('queued', 'claimed', 'dispatching', 'uncertain', 'held');

CREATE UNIQUE INDEX queue_jobs_current ON queue_jobs (site_id)
    WHERE state IN ('claimed', 'dispatching', 'uncertain');

CREATE TABLE queue_site_leases (
    site_id TEXT PRIMARY KEY,
    job_id INTEGER REFERENCES queue_jobs (id),
    owner TEXT,
    expires_at INTEGER,
    generation INTEGER NOT NULL CHECK (generation > 0),
    CHECK (
        (job_id IS NULL AND owner IS NULL AND expires_at IS NULL)
        OR (job_id IS NOT NULL AND owner IS NOT NULL AND expires_at IS NOT NULL)
    )
) STRICT;
