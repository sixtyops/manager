use sqlx::SqliteConnection;

/// Check for armed writes inside the background claim transaction.
pub(crate) async fn should_yield_to_armed_write(
    conn: &mut SqliteConnection,
    site_id: &str,
) -> sqlx::Result<bool> {
    sqlx::query_scalar(
        "SELECT COALESCE((SELECT stopped_at IS NULL FROM config_stop WHERE singleton = 1), 0)
           AND (EXISTS (
               SELECT 1 FROM queue_jobs j
               JOIN config_job_admission a ON a.job_id = j.id
               JOIN config_job_stages s ON s.job_id = j.id
               WHERE j.site_id = ?1 AND j.state = 'queued' AND a.cancelled_at IS NULL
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
           ) OR EXISTS (
               SELECT 1 FROM devices d
               JOIN firmware_rollout_devices m ON m.device_id=d.id
               JOIN firmware_rollouts r ON r.id=m.rollout_id
               WHERE CAST(d.site_id AS TEXT)=?1 AND m.status IN ('pending','in_flight')
                 AND r.status IN ('queued','running')
                 AND r.cutoff_utc_ms > unixepoch('subsec')*1000
                 AND (r.scheduled=0 OR r.start_utc_ms <= unixepoch('subsec')*1000)
                 AND EXISTS (
                     SELECT 1 FROM armed_grants g
                     JOIN hardware_keys k ON k.id=g.key_id AND k.revoked_at IS NULL
                     JOIN users u ON u.id=g.user_id AND u.enabled=1 AND u.role='admin'
                     LEFT JOIN armed_grant_dispatch_bindings b ON b.grant_id=g.id
                     WHERE g.plan_digest=r.plan_digest AND g.window_key=r.window_key
                       AND g.revoked_at IS NULL AND g.expires_at > unixepoch()
                       AND ((g.consumed_at IS NULL AND b.grant_id IS NULL)
                            OR (b.job_kind='firmware_rollout' AND b.job_id=r.id))
                 )
           ))",
    )
    .bind(site_id)
    .fetch_one(conn)
    .await
}
