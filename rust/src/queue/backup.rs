use serde::{Deserialize, Serialize};
use sqlx::{Sqlite, Transaction};

use crate::snapshots::Decision;

use super::{ClaimAudit, ClaimEvent, ClockReading, Lease, LeaseRequest, Queue, QueueError};

pub(crate) const MAX_BACKUP_RECORDS: i64 = 10_000;
const RETRY_WINDOW_MS: i64 = 24 * 60 * 60 * 1_000;

pub(crate) fn retry_cutoff(now: i64) -> i64 {
    now.saturating_sub(RETRY_WINDOW_MS)
}

pub(crate) fn valid_key(device: i64, key: &str) -> bool {
    let Some((actor, operation)) = key
        .strip_prefix(&format!("backup:{device}:"))
        .and_then(|suffix| suffix.split_once(':'))
    else {
        return false;
    };
    actor
        .parse::<i64>()
        .is_ok_and(|id| id > 0 && id.to_string() == actor)
        && !operation.is_empty()
        && operation.len() <= 64
        && operation
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || b"_-".contains(&byte))
}

#[derive(Deserialize, Serialize)]
#[serde(tag = "state", rename_all = "snake_case", deny_unknown_fields)]
pub(crate) enum BackupOutcome {
    Saved(Decision),
    Failed { code: BackupFailure },
}

#[derive(Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum BackupFailure {
    ReadFailed,
    Deadline,
    DeviceChanged,
    InvalidExport,
}

impl BackupOutcome {
    pub(crate) fn state(&self) -> &'static str {
        match self {
            Self::Saved(_) => "done",
            Self::Failed { .. } => "failed",
        }
    }
}

#[cfg_attr(
    not(test),
    expect(dead_code, reason = "The backup worker will read this status")
)]
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum BackupStatus {
    Missing,
    Pending,
    Retryable,
    Finished(String),
}

#[cfg_attr(
    not(test),
    expect(dead_code, reason = "The backup worker will call these services")
)]
impl<A: ClaimAudit> Queue<A> {
    pub(crate) async fn claim_backup(
        &self,
        device: i64,
        site: &str,
        key: &str,
        request: &LeaseRequest<'_>,
        read_clock: impl FnOnce() -> ClockReading,
    ) -> Result<Option<Lease>, QueueError> {
        if !valid_key(device, key) {
            return Err(QueueError::TransitionRejected);
        }
        let mut tx = self.pool.begin_with("BEGIN IMMEDIATE").await?;
        let now = read_clock();
        let Some(current) = self.available_site(&mut tx, site, request, now).await? else {
            tx.rollback().await?;
            return Ok(None);
        };
        if current.is_some() {
            Self::retire_expired_read(&mut tx, site, now.utc_ms).await?;
        }
        if !self.read_permit_available(&mut tx, device, now).await? {
            tx.rollback().await?;
            return Ok(None);
        }
        sqlx::query(
            "DELETE FROM queue_jobs WHERE state IN ('done', 'failed') AND updated_at <= ?
             AND id IN (SELECT job_id FROM queue_backup_jobs)",
        )
        .bind(retry_cutoff(now.utc_ms))
        .execute(&mut *tx)
        .await?;
        let job_id = sqlx::query_scalar(
            "INSERT INTO queue_jobs (operation_key, site_id, state, created_at, updated_at)
             SELECT ?1, ?2, 'claimed', ?3, ?3 FROM devices
             WHERE id = ?4 AND CAST(site_id AS TEXT) = ?2
               AND NOT EXISTS (SELECT 1 FROM queue_jobs WHERE site_id = ?2
                               AND state IN ('claimed', 'dispatching', 'uncertain'))
               AND ((SELECT count(*) FROM queue_backup_jobs) < ?5 OR EXISTS (
                   SELECT 1 FROM queue_jobs JOIN queue_backup_jobs ON id = job_id
                   WHERE operation_key = ?1 AND device_id = ?4 AND state = 'failed' AND result IS NULL
               ))
             ON CONFLICT(operation_key) DO UPDATE SET
                 site_id = excluded.site_id, state = 'claimed', updated_at = excluded.updated_at
             WHERE queue_jobs.state = 'failed' AND EXISTS (
                 SELECT 1 FROM queue_backup_jobs WHERE job_id = queue_jobs.id
                      AND device_id = ?4 AND result IS NULL
             ) RETURNING id",
        )
        .bind(key)
        .bind(site)
        .bind(now.utc_ms)
        .bind(device)
        .bind(MAX_BACKUP_RECORDS)
        .fetch_optional(&mut *tx)
        .await?;
        let Some(job_id) = job_id else {
            tx.commit().await.map_err(QueueError::Commit)?;
            return Ok(None);
        };
        sqlx::query("INSERT INTO queue_backup_jobs (job_id, device_id) VALUES (?, ?) ON CONFLICT DO NOTHING")
            .bind(job_id)
            .bind(device)
            .execute(&mut *tx)
            .await?;
        let lease = Self::grant_lease(&mut tx, site, job_id, request).await?;
        self.audit
            .record_claim(
                &mut tx,
                ClaimEvent {
                    site_id: site,
                    job_id,
                    generation: lease.generation,
                    claimed_at: now.utc_ms,
                },
            )
            .await?;
        self.remember_deadline(&lease, current).await;
        tx.commit().await.map_err(QueueError::Commit)?;
        Ok(Some(lease))
    }

    pub(crate) async fn backup_status(
        &self,
        key: &str,
        read_clock: impl FnOnce() -> ClockReading,
    ) -> Result<BackupStatus, QueueError> {
        let mut tx = self.pool.begin_with("BEGIN IMMEDIATE").await?;
        let row: Option<(Option<String>, i64, String, Option<i64>)> = sqlx::query_as(
            "SELECT b.result, q.updated_at, q.site_id, l.generation
             FROM queue_backup_jobs b JOIN queue_jobs q ON q.id = b.job_id
             LEFT JOIN queue_site_leases l ON l.site_id = q.site_id AND l.job_id = q.id
             WHERE q.operation_key = ?",
        )
        .bind(key)
        .fetch_optional(&mut *tx)
        .await?;
        let now = read_clock();
        let status = match row {
            Some((None, _, site, Some(generation))) => {
                if now.monotonic < self.lease_deadline(&site, generation).await? {
                    BackupStatus::Pending
                } else {
                    BackupStatus::Retryable
                }
            }
            Some((result, updated, _, _)) if updated > retry_cutoff(now.utc_ms) => {
                result.map_or(BackupStatus::Retryable, BackupStatus::Finished)
            }
            _ => BackupStatus::Missing,
        };
        tx.rollback().await?;
        Ok(status)
    }

    /// Record the result and release the permit in the caller's write transaction.
    /// The caller must roll back on error and stop device I/O before the lease deadline.
    pub(crate) async fn finish_backup(
        &self,
        tx: &mut Transaction<'_, Sqlite>,
        lease: &Lease,
        outcome: &BackupOutcome,
        now: ClockReading,
    ) -> Result<(), QueueError> {
        if !self.fence_is_live(tx, lease, now.monotonic).await? {
            return Err(QueueError::TransitionRejected);
        }
        let result = serde_json::to_string(outcome).map_err(|_| QueueError::TransitionRejected)?;
        let updated = sqlx::query(
            "UPDATE queue_backup_jobs SET result = ? WHERE job_id = ? AND result IS NULL",
        )
        .bind(result)
        .bind(lease.job_id)
        .execute(&mut **tx)
        .await?;
        if updated.rows_affected() != 1 {
            return Err(QueueError::TransitionRejected);
        }
        sqlx::query("UPDATE queue_jobs SET state = ?, updated_at = ? WHERE id = ?")
            .bind(outcome.state())
            .bind(now.utc_ms)
            .bind(lease.job_id)
            .execute(&mut **tx)
            .await?;
        Self::release_site(tx, &lease.site_id).await?;
        Ok(())
    }
}
