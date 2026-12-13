use sqlx::SqliteConnection;

/// Return true when background work must yield the site to an armed config job.
///
/// The check runs inside the caller's `BEGIN IMMEDIATE` transaction. It
/// yields only while Global Stop is inactive and the site has a queued,
/// non-cancelled configuration job with a live armed grant. The grant
/// predicate matches `config_jobs::worker::has_active_grant_hex`.
///
/// The outer site/queued/stage check short-circuits on the common path
/// (no queued config job for the site), so the grant lookup below runs
/// rarely. `armed_grants` only grows on physical `YubiKey` armings, and
/// grants expire after 3600s.
pub(crate) async fn should_yield_to_armed_config_job(
    conn: &mut SqliteConnection,
    site_id: &str,
) -> sqlx::Result<bool> {
    sqlx::query_scalar(
        "SELECT COALESCE((SELECT stopped_at IS NULL FROM config_stop WHERE singleton = 1), 0)
           AND EXISTS (
               SELECT 1 FROM queue_jobs j
               JOIN config_job_admission a ON a.job_id = j.id
               JOIN config_job_stages s ON s.job_id = j.id
               WHERE j.site_id = ? AND j.state = 'queued' AND a.cancelled_at IS NULL
                 AND s.state NOT IN ('held', 'complete')
                 AND a.claim_window_ordinal IS NOT NULL AND a.claim_window_ordinal > 0
                 AND s.stage_targets_json != '[]'
                 AND EXISTS (
                     SELECT 1 FROM armed_grants g
                     JOIN hardware_keys k ON k.id = g.key_id AND k.revoked_at IS NULL
                     JOIN users u ON u.id = g.user_id AND u.enabled = 1 AND u.role = 'admin'
                     WHERE g.plan_digest = lower(hex(a.intent_digest))
                       AND g.revoked_at IS NULL AND g.expires_at > unixepoch()
                 )
           )",
    )
    .bind(site_id)
    .fetch_one(conn)
    .await
}
