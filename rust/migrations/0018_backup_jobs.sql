CREATE TABLE queue_backup_jobs (
    job_id INTEGER PRIMARY KEY REFERENCES queue_jobs(id) ON DELETE CASCADE,
    device_id INTEGER NOT NULL,
    result TEXT CHECK (result IS NULL OR (length(result) <= 256 AND json_valid(result)))
) STRICT;
