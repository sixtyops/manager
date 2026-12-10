ALTER TABLE config_job_stages ADD COLUMN apply_attempt_id INTEGER;
ALTER TABLE config_job_stages ADD COLUMN rollback_attempt_id INTEGER;
