use std::time::Instant;

use serde::{Deserialize, Serialize};
use sqlx::{Sqlite, SqliteConnection, Transaction};

use crate::snapshots::Decision;

use super::{ClaimAudit, ClaimEvent, ClockReading, Lease, LeaseRequest, Queue, QueueError};

pub(crate) const MAX_BACKUP_RECORDS: i64 = 10_000;
pub(crate) const DAILY_INTERVAL_MS: i64 = 86_400_000;
const RETRY_WINDOW_MS: i64 = 24 * 60 * 60 * 1_000;
const CLOCK_SKEW_MS: i64 = 5 * 60 * 1_000;

pub(crate) fn retry_cutoff(now: i64) -> i64 {
    now.saturating_sub(RETRY_WINDOW_MS)
}

pub(crate) fn retry_latest(now: i64) -> i64 {
    now.saturating_add(CLOCK_SKEW_MS)
}

pub(crate) fn valid_key(device: i64, key: &str) -> bool {
    let Some((actor, operation)) = key
        .strip_prefix(&format!("backup:{device}:"))
        .and_then(|suffix| suffix.split_once(':'))
    else {
        return false;
    };
    (actor == "0"
        && operation.strip_prefix("daily-").is_some_and(|day| {
            day.parse::<u64>()
                .is_ok_and(|number| number.to_string() == day)
        })
        || actor
            .parse::<i64>()
            .is_ok_and(|id| id > 0 && id.to_string() == actor))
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

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum BackupStatus {
    Missing,
    Pending,
    Retryable,
    Finished(String),
}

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
        let scheduled = key.starts_with(&format!("backup:{device}:0:"));
        let mut tx = self.pool.begin_with("BEGIN IMMEDIATE").await?;
        let now = read_clock();
        if scheduled
            && sqlx::query_scalar::<_, bool>(
                "SELECT EXISTS (SELECT 1 FROM config_backup_status
                                WHERE device_id = ?1 AND last_success_at > ?2)
                     OR EXISTS (
                         SELECT 1 FROM queue_jobs q JOIN queue_backup_jobs b ON b.job_id = q.id
                         WHERE q.operation_key >= ('backup:' || ?1 || ':0:daily-')
                           AND q.operation_key < ('backup:' || ?1 || ':0:daily.')
                           AND q.updated_at > ?2 AND b.result IS NOT NULL
                     )",
            )
            .bind(device)
            .bind(now.utc_ms.saturating_sub(DAILY_INTERVAL_MS))
            .fetch_one(&mut *tx)
            .await?
        {
            tx.rollback().await?;
            return Ok(None);
        }
        let Some(current) = self.available_site(&mut tx, site, request, now).await? else {
            tx.rollback().await?;
            return Ok(None);
        };
        // Yield the site to an armed queued config job while Global Stop is inactive.
        if super::yield_guard::should_yield_to_armed_config_job(&mut tx, site).await? {
            tx.rollback().await?;
            return Ok(None);
        }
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
        let reclaimed = self.reclaim_backup_slot(&mut tx, key, now).await?;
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
            self.forget_reclaimed_backup(reclaimed).await;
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
        self.forget_reclaimed_backup(reclaimed).await;
        Ok(Some(lease))
    }

    async fn reclaim_backup_slot(
        &self,
        conn: &mut SqliteConnection,
        key: &str,
        now: ClockReading,
    ) -> Result<Option<(String, i64, Instant)>, QueueError> {
        // At capacity, reuse one abandoned slot and keep all completed results.
        let candidates: Vec<(i64, Option<String>, Option<i64>)> = sqlx::query_as(
            "SELECT q.id, l.site_id, l.generation
             FROM queue_backup_jobs b JOIN queue_jobs q ON q.id = b.job_id
             LEFT JOIN queue_site_leases l ON l.site_id = q.site_id AND l.job_id = q.id
             WHERE (SELECT count(*) FROM queue_backup_jobs) >= ?
               AND NOT EXISTS (SELECT 1 FROM queue_jobs WHERE operation_key = ?)
               AND b.result IS NULL
               AND ((q.state = 'failed' AND l.job_id IS NULL)
                    OR (q.state = 'claimed' AND l.job_id IS NOT NULL))
             ORDER BY q.id",
        )
        .bind(MAX_BACKUP_RECORDS)
        .bind(key)
        .fetch_all(&mut *conn)
        .await?;
        for (job_id, site, generation) in candidates {
            let expired = if let (Some(site), Some(generation)) = (site, generation) {
                let deadline = self.lease_deadline(&site, generation).await?;
                if now.monotonic < deadline {
                    continue;
                }
                Self::release_site(conn, &site).await?;
                Some((site, generation, deadline))
            } else {
                None
            };
            sqlx::query("DELETE FROM queue_jobs WHERE id = ?")
                .bind(job_id)
                .execute(&mut *conn)
                .await?;
            return Ok(expired);
        }
        Ok(None)
    }

    pub(crate) async fn backup_status(
        &self,
        key: &str,
        read_clock: impl FnOnce() -> ClockReading,
    ) -> Result<BackupStatus, QueueError> {
        let mut tx = self.pool.begin_with("BEGIN IMMEDIATE").await?;
        let now = read_clock();
        let row: Option<(Option<String>, String, Option<i64>)> = sqlx::query_as(
            "SELECT b.result, q.site_id, l.generation
             FROM queue_backup_jobs b JOIN queue_jobs q ON q.id = b.job_id
             LEFT JOIN queue_site_leases l ON l.site_id = q.site_id AND l.job_id = q.id
             WHERE q.operation_key = ?1
               AND ((b.result IS NULL AND l.generation IS NOT NULL)
                    OR (q.updated_at > ?2 AND q.updated_at <= ?3 AND q.created_at <= ?3))",
        )
        .bind(key)
        .bind(retry_cutoff(now.utc_ms))
        .bind(retry_latest(now.utc_ms))
        .fetch_optional(&mut *tx)
        .await?;
        let status = match row {
            Some((None, site, Some(generation))) => {
                if now.monotonic < self.lease_deadline(&site, generation).await? {
                    BackupStatus::Pending
                } else {
                    BackupStatus::Retryable
                }
            }
            Some((result, _, _)) => result.map_or(BackupStatus::Retryable, BackupStatus::Finished),
            _ => BackupStatus::Missing,
        };
        tx.rollback().await?;
        Ok(status)
    }

    /// Record the result and release the permit in the caller's write transaction.
    /// The caller must roll back on error and stop device I/O before the lease deadline.
    /// Call `forget_backup` after commit or readback confirms completion.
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

    /// Remove the deadline after the caller confirms completion.
    pub(crate) async fn forget_backup(&self, lease: &Lease) {
        self.forget_backup_deadline(&lease.site_id, lease.generation, lease.deadline.instant)
            .await;
    }

    async fn forget_reclaimed_backup(&self, expired: Option<(String, i64, Instant)>) {
        if let Some((site, generation, deadline)) = expired {
            self.forget_backup_deadline(&site, generation, deadline)
                .await;
        }
    }

    async fn forget_backup_deadline(&self, site: &str, generation: i64, deadline: Instant) {
        let mut deadlines = self.deadlines.lock().await;
        if let Some(entries) = deadlines.get_mut(site) {
            if entries
                .get(&generation)
                .is_some_and(|entry| entry.instant == deadline && entry.poll_key.is_none())
            {
                entries.remove(&generation);
            }
            if entries.is_empty() {
                deadlines.remove(site);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::valid_key;

    #[test]
    fn system_actor_accepts_a_canonical_daily_key() {
        assert!(valid_key(1, "backup:1:0:daily-20448"));
    }

    #[test]
    fn system_actor_rejects_other_operations() {
        for operation in [
            "manual", "daily", "daily-", "daily--1", "daily-01", "daily-+1",
        ] {
            assert!(
                !valid_key(1, &format!("backup:1:0:{operation}")),
                "{operation}"
            );
        }
    }

    #[test]
    fn backup_key_rejects_negative_or_padded_actor_ids() {
        for actor in ["-1", "-0", "00", "01", "+1"] {
            assert!(
                !valid_key(1, &format!("backup:1:{actor}:daily-1")),
                "{actor}"
            );
        }
    }
}
