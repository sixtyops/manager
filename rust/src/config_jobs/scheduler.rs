#![cfg_attr(
    not(test),
    allow(
        dead_code,
        reason = "B8d2 (#1235) connects the drift planner to this admission path"
    )
)]

use sha2::{Digest, Sha256};
use sqlx::SqlitePool;

use crate::{auth::standards::drift::Plan, queue::MAX_QUEUED_JOBS};

#[derive(Debug, thiserror::Error)]
pub(crate) enum Error {
    #[error("The scheduler plan is invalid.")]
    InvalidPlan,
    #[error("The scheduler queue is full.")]
    Full,
    #[error(transparent)]
    Database(#[from] sqlx::Error),
    #[error(transparent)]
    Encoding(#[from] serde_json::Error),
}

/// Admit one authorized Safe drift plan. The planner key is the durable queue key.
/// The queue job, scheduler identity, and first stage commit together.
pub(crate) async fn admit_safe_plan(
    pool: &SqlitePool,
    site_id: &str,
    plan: &Plan,
    now_ms: i64,
) -> Result<i64, Error> {
    let key = plan.key.as_str();
    if plan.key.device_id <= 0
        || plan.key.revision <= 0
        || site_id.is_empty()
        || !matches!(plan.key.field.as_str(), "ntp" | "syslog" | "snmp")
    {
        return Err(Error::InvalidPlan);
    }
    let targets = serde_json::to_string(&[plan.key.device_id])?;
    let intent = serde_json::to_string(&(
        plan.key.device_id,
        &plan.key.field,
        plan.key.revision,
        &plan.expected,
        plan.assignment_id,
    ))?;
    let key_digest = Sha256::digest(key.as_bytes());
    let intent_digest = Sha256::digest(intent.as_bytes());
    let mut tx = pool.begin_with("BEGIN IMMEDIATE").await?;
    if let Some(id) = sqlx::query_scalar("SELECT id FROM queue_jobs WHERE operation_key = ?")
        .bind(&key)
        .fetch_optional(&mut *tx)
        .await?
    {
        tx.rollback().await?;
        return Ok(id);
    }
    let Some(job_id) = sqlx::query_scalar::<_, i64>(
        "INSERT INTO queue_jobs (operation_key, site_id, state, created_at, updated_at)
         SELECT ?, ?, 'queued', ?, ? WHERE
         (SELECT count(*) FROM queue_jobs WHERE state = 'queued') < ? RETURNING id",
    )
    .bind(&key)
    .bind(site_id)
    .bind(now_ms)
    .bind(now_ms)
    .bind(MAX_QUEUED_JOBS)
    .fetch_optional(&mut *tx)
    .await?
    else {
        return Err(Error::Full);
    };
    sqlx::query(
        "INSERT INTO config_job_admission
         (job_id, actor_id, actor, request_id, key_digest, intent_digest, intent_json,
          target_ids, claim_window_ordinal)
         VALUES (?, 0, 'scheduler', ?, ?, ?, ?, ?, 1)",
    )
    .bind(job_id)
    .bind(&key)
    .bind(key_digest.as_slice())
    .bind(intent_digest.as_slice())
    .bind(&intent)
    .bind(&targets)
    .execute(&mut *tx)
    .await?;
    sqlx::query(
        "INSERT INTO config_job_stages (job_id, state, stage_targets_json, updated_at)
         VALUES (?, 'ap_pending', ?, ?)",
    )
    .bind(job_id)
    .bind(&targets)
    .bind(now_ms)
    .execute(&mut *tx)
    .await?;
    sqlx::query(
        "INSERT INTO config_stage_events (job_id, from_state, to_state, detail, at)
         VALUES (?, 'new', 'ap_pending', 'scheduler admitted safe plan', ?)",
    )
    .bind(job_id)
    .bind(now_ms)
    .execute(&mut *tx)
    .await?;
    tx.commit().await?;
    Ok(job_id)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::auth::standards::drift::{Plan, PlanKey};
    use crate::bootstrap::storage::MIGRATIONS;
    use sqlx::sqlite::SqlitePoolOptions;

    fn plan() -> Plan {
        Plan {
            key: PlanKey {
                device_id: 7,
                field: "ntp".into(),
                revision: 1,
            },
            expected: serde_json::json!("192.0.2.1"),
            assignment_id: 3,
        }
    }

    #[tokio::test]
    async fn repeated_plan_admission_returns_the_persisted_job()
    -> Result<(), Box<dyn std::error::Error>> {
        let file = tempfile::NamedTempFile::new()?;
        let options = sqlx::sqlite::SqliteConnectOptions::new()
            .filename(file.path())
            .create_if_missing(true);
        let pool = SqlitePoolOptions::new()
            .max_connections(1)
            .connect_with(options)
            .await?;
        MIGRATIONS.run(&pool).await?;
        sqlx::query("INSERT INTO sites (id, name) VALUES (1, 'site')")
            .execute(&pool)
            .await?;
        let first = admit_safe_plan(&pool, "1", &plan(), 10).await?;
        let again = admit_safe_plan(&pool, "1", &plan(), 11).await?;
        assert_eq!(first, again);
        assert_eq!(
            sqlx::query_scalar::<_, i64>(
                "SELECT count(*) FROM queue_jobs WHERE operation_key = '7:ntp:1'"
            )
            .fetch_one(&pool)
            .await?,
            1
        );
        assert_eq!(
            sqlx::query_scalar::<_, i64>("SELECT count(*) FROM config_job_stages WHERE job_id = ?")
                .bind(first)
                .fetch_one(&pool)
                .await?,
            1
        );
        pool.close().await;
        Ok(())
    }
}
