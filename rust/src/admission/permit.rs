use super::{ClaimAudit, ClockReading, Lease, MAX_QUEUED_JOBS, Queue, QueueError};
use crate::{admission::audit, stop};
use sqlx::{SqliteConnection, SqlitePool};

/// Proof that Manager committed one dispatch intent for a target.
#[must_use]
pub struct DispatchPermit {
    job_id: i64,
    target_id: i64,
}

impl DispatchPermit {
    /// The job that owns the attempt.
    #[must_use]
    pub fn job_id(&self) -> i64 {
        self.job_id
    }

    /// The only target this permit authorizes.
    #[must_use]
    pub fn target_id(&self) -> i64 {
        self.target_id
    }
}

/// A known result for the outstanding attempt.
#[derive(Clone, Copy)]
pub enum AttemptOutcome {
    /// The target applied the change.
    Succeeded,
    /// The attempt failed and the job must stop.
    Failed,
    /// Readback confirms the write had no effect and cannot take effect later.
    NoEffect,
}

impl<A: ClaimAudit> Queue<A> {
    pub(crate) fn pool(&self) -> &SqlitePool {
        &self.pool
    }

    pub(crate) async fn insert_admitted(
        conn: &mut SqliteConnection,
        request_id: &str,
        site_id: &str,
        now: i64,
    ) -> Result<i64, QueueError> {
        sqlx::query_scalar(
            "INSERT INTO queue_jobs (operation_key, site_id, state, created_at, updated_at)
             SELECT 'config:' || ?1, ?2, 'queued', ?3, ?3 WHERE (
                 SELECT count(*) FROM queue_jobs WHERE state = 'queued'
             ) < ?4 RETURNING id",
        )
        .bind(request_id)
        .bind(site_id)
        .bind(now)
        .bind(MAX_QUEUED_JOBS)
        .fetch_optional(conn)
        .await?
        .ok_or(QueueError::Full)
    }

    /// Commit one dispatch intent under a live lease, while Stop is clear.
    ///
    /// # Errors
    ///
    /// Return an error if Stop is set, the fence or target fails, or SQLite
    /// cannot commit the intent and start audit together. Read back uncertain
    /// dispatch state before a retry after a commit error.
    pub async fn grant_permit(
        &self,
        lease: &Lease,
        target_id: i64,
        read_clock: impl FnOnce() -> ClockReading,
    ) -> Result<DispatchPermit, QueueError> {
        let mut tx = self.pool.begin_with("BEGIN IMMEDIATE").await?;
        if stop::stopped(&mut tx).await? {
            return Err(QueueError::TransitionRejected);
        }
        let now = read_clock();
        let eligible: bool = sqlx::query_scalar(
            "SELECT EXISTS (SELECT 1 FROM config_job_admission a
             JOIN queue_jobs j ON j.id = a.job_id
             JOIN queue_site_leases l ON l.job_id = j.id AND l.site_id = j.site_id
             JOIN devices d ON d.id = ?1 AND CAST(d.site_id AS TEXT) = j.site_id
             WHERE j.state = 'claimed' AND l.site_id = ?2 AND l.job_id = ?3
               AND l.owner = ?4 AND l.generation = ?5 AND l.expires_at = ?6
               AND a.dispatch_audit_id IS NULL
               AND EXISTS (SELECT 1 FROM json_each(a.target_ids) WHERE value = ?1))",
        )
        .bind(target_id)
        .bind(&lease.site_id)
        .bind(lease.job_id)
        .bind(&lease.owner)
        .bind(lease.generation)
        .bind(lease.expires_at)
        .fetch_one(&mut *tx)
        .await?;
        if !eligible
            || now.monotonic >= self.lease_deadline(&lease.site_id, lease.generation).await?
        {
            return Err(QueueError::TransitionRejected);
        }
        sqlx::query_scalar::<_, i64>(
            "UPDATE queue_jobs SET state = 'dispatching', updated_at = ? WHERE id = ? RETURNING id",
        )
        .bind(now.utc_ms)
        .bind(lease.job_id)
        .fetch_one(&mut *tx)
        .await?;
        let attempt_id = audit::record_attempt(&mut tx, lease.job_id, target_id, None).await?;
        sqlx::query(
            "UPDATE config_job_admission SET dispatch_target_id = ?, dispatch_audit_id = ?
             WHERE job_id = ?",
        )
        .bind(target_id)
        .bind(attempt_id)
        .bind(lease.job_id)
        .execute(&mut *tx)
        .await?;
        tx.commit().await.map_err(QueueError::Commit)?;
        Ok(DispatchPermit {
            job_id: lease.job_id,
            target_id,
        })
    }

    /// Commit the known result of the outstanding permit and release the lease.
    ///
    /// An active or recovery lease can finish during Stop. Remaining work
    /// requires a fresh claim and permit. Keep unknown effects in recovery.
    ///
    /// # Errors
    ///
    /// A stale fence or missing attempt rejects the outcome. A storage or
    /// audit error rolls back the result. Read back state on a commit error.
    pub async fn record_outcome(
        &self,
        lease: &Lease,
        outcome: AttemptOutcome,
        read_clock: impl FnOnce() -> ClockReading,
    ) -> Result<(), QueueError> {
        let mut tx = self.pool.begin_with("BEGIN IMMEDIATE").await?;
        let now = read_clock();
        let (target_id, attempt_id): (i64, i64) = sqlx::query_as(
            "SELECT a.dispatch_target_id, a.dispatch_audit_id FROM config_job_admission a
             JOIN queue_jobs j ON j.id = a.job_id
             JOIN queue_site_leases l ON l.job_id = j.id AND l.site_id = j.site_id
             WHERE j.state IN ('dispatching', 'uncertain') AND a.dispatch_audit_id IS NOT NULL
               AND l.site_id = ? AND l.job_id = ? AND l.owner = ? AND l.generation = ?
               AND l.expires_at = ?",
        )
        .bind(&lease.site_id)
        .bind(lease.job_id)
        .bind(&lease.owner)
        .bind(lease.generation)
        .bind(lease.expires_at)
        .fetch_optional(&mut *tx)
        .await?
        .ok_or(QueueError::TransitionRejected)?;
        if now.monotonic >= self.lease_deadline(&lease.site_id, lease.generation).await?
        {
            return Err(QueueError::TransitionRejected);
        }

        let remaining: i64 = sqlx::query_scalar(
            "UPDATE config_job_admission SET dispatch_target_id = NULL, dispatch_audit_id = NULL,
                 target_ids = CASE WHEN ? THEN json_remove(target_ids, (
                     SELECT '$[' || key || ']' FROM json_each(target_ids) WHERE value = ?
                 )) ELSE target_ids END
             WHERE job_id = ? RETURNING json_array_length(target_ids)",
        )
        .bind(matches!(outcome, AttemptOutcome::Succeeded))
        .bind(target_id)
        .bind(lease.job_id)
        .fetch_one(&mut *tx)
        .await?;
        let (result, state) = match outcome {
            AttemptOutcome::Failed => ("failed", "failed"),
            AttemptOutcome::Succeeded if remaining == 0 => ("succeeded", "done"),
            AttemptOutcome::Succeeded => ("succeeded", "claimed"),
            AttemptOutcome::NoEffect => ("no_effect", "claimed"),
        };
        let state = if state == "claimed" && stop::stopped(&mut tx).await? {
            "held"
        } else {
            state
        };
        sqlx::query("UPDATE queue_jobs SET state = ?, updated_at = ? WHERE id = ?")
            .bind(state)
            .bind(now.utc_ms)
            .bind(lease.job_id)
            .execute(&mut *tx)
            .await?;
        Self::release_site(&mut tx, &lease.site_id).await?;
        audit::record_attempt(&mut tx, lease.job_id, target_id, Some((attempt_id, result))).await?;
        tx.commit().await.map_err(QueueError::Commit)?;
        self.retire_deadline(lease).await;
        Ok(())
    }
}
