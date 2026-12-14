ALTER TABLE armed_grant_dispatch_bindings
    ADD COLUMN job_kind TEXT NOT NULL DEFAULT 'firmware_rollout'
    CHECK (job_kind IN ('firmware_rollout', 'config_job'));

-- Match the signed config intent even when a rollout has the same numeric ID.
UPDATE armed_grant_dispatch_bindings AS b
SET job_kind = 'config_job'
WHERE EXISTS (
    SELECT 1 FROM config_job_admission c
    JOIN armed_grants g ON g.id = b.grant_id
    WHERE c.job_id = b.job_id AND lower(hex(c.intent_digest)) = g.plan_digest
);

CREATE INDEX IF NOT EXISTS idx_armed_grant_dispatch_bindings_kind_job
    ON armed_grant_dispatch_bindings(job_kind, job_id);
