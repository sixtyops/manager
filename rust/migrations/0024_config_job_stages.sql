CREATE TABLE config_job_stages (
    job_id INTEGER PRIMARY KEY REFERENCES config_job_admission(job_id) ON DELETE CASCADE,
    state TEXT NOT NULL CHECK (state IN (
        'ap_pending', 'ap_applying', 'ap_verifying', 'ap_passed',
        'site_pending', 'site_applying', 'site_verifying', 'site_passed',
        'fleet_pending', 'fleet_applying', 'fleet_verifying', 'held', 'paused',
        'rollback_pending', 'rollback_verifying', 'complete'
    )),
    resume_state TEXT CHECK (resume_state IN (
        'ap_pending', 'ap_applying', 'ap_verifying', 'ap_passed',
        'site_pending', 'site_applying', 'site_verifying', 'site_passed',
        'fleet_pending', 'fleet_applying', 'fleet_verifying', 'held',
        'rollback_pending', 'rollback_verifying'
    )),
    stage_targets_json TEXT NOT NULL,
    snapshot_ref TEXT,
    updated_at INTEGER NOT NULL,
    CHECK ((state = 'paused' AND resume_state IS NOT NULL) OR
           (state != 'paused' AND resume_state IS NULL))
) STRICT;
CREATE TABLE config_stage_events (
    id INTEGER PRIMARY KEY,
    job_id INTEGER NOT NULL REFERENCES config_job_stages(job_id) ON DELETE CASCADE,
    from_state TEXT NOT NULL,
    to_state TEXT NOT NULL,
    detail TEXT NOT NULL,
    at INTEGER NOT NULL
) STRICT;
CREATE INDEX config_stage_events_job ON config_stage_events(job_id, id);
