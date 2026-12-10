use super::{
    ClaimAudit, ClockReading, Lease, MAX_QUEUED_JOBS, Queue, QueueError, windows::Decision,
};
use crate::{admission::audit, config_preview::approval, recovery::SecretStore, stop};
use sqlx::{Acquire, SqliteConnection, SqlitePool};

#[path = "reconcile.rs"]
mod reconcile;

#[path = "schedule.rs"]
mod schedule;

#[path = "tachyon.rs"]
mod tachyon;

use tachyon::{PostPush, PrePush};

/// The approved intent and AP ownership observed before requesting dispatch.
pub struct DispatchFence<'a> {
    pub ap_id: i64,
    pub intent_digest: &'a [u8],
    /// Read before any preflight observations.
    pub restore_epoch: i64,
}

/// Proof that Manager committed one dispatch intent for a target.
#[must_use]
pub struct DispatchPermit {
    job: i64,
    target: i64,
    attempt: i64,
}

impl DispatchPermit {
    /// The start audit ID also identifies the durable attempt.
    #[must_use]
    pub fn attempt_id(&self) -> i64 {
        self.attempt
    }

    /// The job that owns the attempt.
    #[must_use]
    pub fn job_id(&self) -> i64 {
        self.job
    }

    /// The only target this permit authorizes.
    #[must_use]
    pub fn target_id(&self) -> i64 {
        self.target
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

enum ResultEvidence<'a> {
    Known(AttemptOutcome),
    Tachyon(PostPush<'a>),
}

impl<A: ClaimAudit> Queue<A> {
    pub(crate) fn pool(&self) -> &SqlitePool {
        &self.pool
    }

    pub(super) async fn store_claim_window(
        conn: &mut SqliteConnection,
        job_id: i64,
        admission: Option<Decision>,
        ordinal: Option<std::num::NonZeroUsize>,
    ) -> sqlx::Result<()> {
        let (date, cutoff, ordinal) = match (admission, ordinal) {
            (Some(Decision::Admit(window)), Some(ordinal)) => (
                Some(window.start_date.to_string()),
                Some(window.cutoff_utc_ms),
                Some(
                    i64::try_from(ordinal.get())
                        .map_err(|error| sqlx::Error::Encode(Box::new(error)))?,
                ),
            ),
            _ => (None, None, None),
        };
        sqlx::query(
            "UPDATE config_job_admission SET claim_window_start_date = ?, claim_window_cutoff_at = ?,
                 claim_window_ordinal = ?
             WHERE job_id = ?",
        )
        .bind(date)
        .bind(cutoff)
        .bind(ordinal)
        .bind(job_id)
        .execute(conn)
        .await?;
        Ok(())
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

    /// Read the activation epoch before preflight. A restore invalidates earlier observations.
    ///
    /// # Errors
    ///
    /// Returns a storage error if SQLite cannot read the epoch.
    pub async fn restore_epoch(&self) -> Result<i64, QueueError> {
        Ok(
            sqlx::query_scalar("SELECT COALESCE(max(id), 0) FROM recovery_restores")
                .fetch_one(&self.pool)
                .await?,
        )
    }

    /// Load the saved approval digest and restore epoch for a claimed job.
    /// Call before reading the target for dispatch. The permit rechecks the fence.
    ///
    /// # Errors
    ///
    /// Returns an error if the approval is missing or SQLite cannot read the fence.
    pub async fn dispatch_context(&self, lease: &Lease) -> Result<([u8; 32], i64), QueueError> {
        let (digest, epoch): (Vec<u8>, i64) = sqlx::query_as(
            "SELECT intent_digest, (SELECT COALESCE(max(id), 0) FROM recovery_restores)
             FROM config_job_admission WHERE job_id = ?",
        )
        .bind(lease.job_id)
        .fetch_optional(&self.pool)
        .await?
        .ok_or(QueueError::TransitionRejected)?;
        Ok((
            digest
                .try_into()
                .map_err(|_| QueueError::TransitionRejected)?,
            epoch,
        ))
    }

    /// Check a scheduled target's lease and dispatch fence before device I/O.
    /// The permit repeats these checks under its write transaction.
    pub(crate) async fn validate_dispatch_context(
        &self,
        lease: &Lease,
        target_id: i64,
        fence: &DispatchFence<'_>,
        read_clock: impl Fn() -> ClockReading,
    ) -> Result<(), QueueError> {
        let mut tx = self.pool.begin_with("BEGIN IMMEDIATE").await?;
        if stop::stopped(&mut tx).await? {
            return Err(QueueError::TransitionRejected);
        }
        let now = read_clock();
        let Decision::Admit(window) =
            schedule::admission(&mut tx, lease.job_id, now.utc_ms).await?
        else {
            return Err(QueueError::TransitionRejected);
        };
        let authorized: bool = sqlx::query_scalar(
            "SELECT EXISTS (
                SELECT 1 FROM config_job_admission a
                JOIN queue_jobs j ON j.id = a.job_id
                JOIN devices d ON d.id = ?1 AND CAST(d.site_id AS TEXT) = j.site_id
                JOIN devices ap ON ap.id = COALESCE(d.parent_device_id, d.id)
                               AND ap.site_id = d.site_id AND ap.role = 'ap'
                JOIN queue_site_leases l ON l.site_id = j.site_id AND l.job_id = j.id
                WHERE j.id = ?2 AND j.site_id = ?3 AND j.state = 'claimed'
                  AND l.owner = ?4 AND l.generation = ?5 AND l.expires_at = ?6
                  AND ap.id = ?7 AND a.intent_digest = ?8 AND a.cancelled_at IS NULL
                  AND a.dispatch_audit_id IS NULL AND a.claim_window_start_date = ?9
                  AND a.claim_window_cutoff_at > ?10
                  AND ?11 = (SELECT COALESCE(max(id), 0) FROM recovery_restores)
                  AND EXISTS (SELECT 1 FROM json_each(a.target_ids) WHERE value = ?1)
                  AND NOT EXISTS (
                    SELECT 1 FROM config_write_attempts w
                    WHERE w.outcome IS NULL AND (w.ap_id = ap.id OR w.ap_id IS NULL)
                  )
                  AND NOT EXISTS (
                    SELECT 1 FROM config_write_attempts w
                    WHERE w.outcome IS NULL AND w.target_id = ?1
                  )
                  AND NOT EXISTS (
                    SELECT 1 FROM config_failure_holds h
                    WHERE h.resolved_at IS NULL OR h.window_cutoff_at > ?10
                       OR h.window_start_date >= ?9
                  )
            )",
        )
        .bind(target_id)
        .bind(lease.job_id)
        .bind(&lease.site_id)
        .bind(&lease.owner)
        .bind(lease.generation)
        .bind(lease.expires_at)
        .bind(fence.ap_id)
        .bind(fence.intent_digest)
        .bind(window.start_date.to_string())
        .bind(now.utc_ms)
        .bind(fence.restore_epoch)
        .fetch_one(&mut *tx)
        .await?;
        if !authorized || now.utc_ms >= window.cutoff_utc_ms {
            return Err(QueueError::TransitionRejected);
        }
        if !self.fence_is_live(&mut tx, lease, now.monotonic).await? {
            return Err(QueueError::TransitionRejected);
        }
        tx.rollback().await?;
        Ok(())
    }

    /// Commit one dispatch intent under a live lease in an open window.
    ///
    /// # Errors
    ///
    /// Returns an error when a safety check fails or SQLite cannot commit.
    /// Read back uncertain dispatch state after a commit error.
    pub(crate) async fn grant_permit(
        &self,
        config_store: &SecretStore,
        lease: &Lease,
        target_id: i64,
        fence: &DispatchFence<'_>,
        read_clock: impl Fn() -> ClockReading,
    ) -> Result<DispatchPermit, QueueError> {
        self.grant_with_capture(config_store, lease, target_id, fence, read_clock, None)
            .await
    }

    #[expect(
        clippy::too_many_lines,
        reason = "Commit permit, snapshot and reservation together"
    )]
    async fn grant_with_capture(
        &self,
        config_store: &SecretStore,
        lease: &Lease,
        target_id: i64,
        fence: &DispatchFence<'_>,
        read_clock: impl Fn() -> ClockReading,
        capture: Option<&PrePush<'_>>,
    ) -> Result<DispatchPermit, QueueError> {
        let _slot = config_store.slot_readers.read().await;
        let mut tx = self.pool.begin_with("BEGIN IMMEDIATE").await?;
        if stop::stopped(&mut tx).await? {
            return Err(QueueError::TransitionRejected);
        }
        let now = read_clock();
        let Decision::Admit(window) =
            schedule::admission(&mut tx, lease.job_id, now.utc_ms).await?
        else {
            return Err(QueueError::TransitionRejected);
        };
        let window_date = window.start_date.to_string();
        let (window_cutoff, reserved_ap_id): (i64, i64) = sqlx::query_as(
            "SELECT min(a.claim_window_cutoff_at, ?8), ap.id
             FROM config_job_admission a
             JOIN queue_jobs j ON j.id = a.job_id
             JOIN devices d ON d.id = ?1 AND CAST(d.site_id AS TEXT) = j.site_id
             JOIN devices ap ON ap.id = COALESCE(d.parent_device_id, d.id)
                            AND ap.site_id = d.site_id AND ap.role = 'ap'
             WHERE j.state = 'claimed' AND j.id = ?2 AND j.site_id = ?3 AND ap.id = ?4
               AND a.intent_digest = ?5 AND a.cancelled_at IS NULL AND a.dispatch_audit_id IS NULL
               AND ?6 = (SELECT COALESCE(max(id), 0) FROM recovery_restores)
               AND a.claim_window_start_date = ?7
               AND ?9 < min(a.claim_window_cutoff_at, ?8)
               AND EXISTS (SELECT 1 FROM json_each(a.target_ids) WHERE value = ?1)
               AND NOT EXISTS (
                   SELECT 1 FROM config_write_attempts w
                   WHERE w.outcome IS NULL AND (w.ap_id = ap.id OR w.ap_id IS NULL)
               )
               AND NOT EXISTS (
                   SELECT 1 FROM config_write_attempts w WHERE w.target_id = ?1 AND w.outcome IS NULL
               )
               AND NOT EXISTS (
                   SELECT 1 FROM config_failure_holds h
                   WHERE h.resolved_at IS NULL OR h.window_cutoff_at > ?9 OR h.window_start_date >= ?7
               )",
        )
        .bind(target_id)
        .bind(lease.job_id)
        .bind(&lease.site_id)
        .bind(fence.ap_id)
        .bind(fence.intent_digest)
        .bind(fence.restore_epoch)
        .bind(&window_date)
        .bind(window.cutoff_utc_ms)
        .bind(now.utc_ms)
        .fetch_optional(&mut *tx)
        .await?
        .ok_or(QueueError::TransitionRejected)?;
        if !self.fence_is_live(&mut tx, lease, now.monotonic).await? {
            return Err(QueueError::TransitionRejected);
        }
        let observed_at = jiff::Timestamp::from_millisecond(now.utc_ms)
            .map_err(|_| QueueError::TransitionRejected)?;
        let firmware_fresh_until_ms = match approval::check_permit(
            config_store,
            &mut tx,
            lease.job_id,
            target_id,
            observed_at,
            capture.map(|pre| (pre.firmware, pre.server)),
        )
        .await
        {
            Ok(deadline) => Some(deadline),
            Err(QueueError::TransitionRejected) => None,
            Err(error) => return Err(error),
        };
        let mut pre_push_tx = tx.begin().await?;
        let (pre_push, proof) = if let (Some(pre), Some(_)) = (capture, firmware_fresh_until_ms) {
            if !tachyon::matches_inventory(&mut pre_push_tx, target_id, pre.target, pre.firmware)
                .await?
            {
                return Err(QueueError::TransitionRejected);
            }
            let verification = tachyon::capture_proof(config_store, &mut pre_push_tx, pre).await?;
            let Some(export) = pre.before.as_object() else {
                return Err(QueueError::TransitionRejected);
            };
            let snapshot = tachyon::snapshot(
                config_store,
                &mut pre_push_tx,
                target_id,
                now.utc_ms,
                export.clone(),
            )
            .await?;
            (Some(snapshot), Some(verification))
        } else {
            (None, None)
        };
        let ready = read_clock();
        if ready.utc_ms >= window_cutoff
            || schedule::admission(&mut pre_push_tx, lease.job_id, ready.utc_ms).await?
                != Decision::Admit(window)
            || !self
                .fence_is_live(&mut pre_push_tx, lease, ready.monotonic)
                .await?
        {
            return Err(QueueError::TransitionRejected);
        }
        if !finish_capture(pre_push_tx, firmware_fresh_until_ms, ready.utc_ms).await? {
            Self::record_preflight_hold(&mut tx, lease, ready.utc_ms).await?;
            tx.commit().await.map_err(QueueError::Commit)?;
            self.retire_deadline(lease).await;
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
            "INSERT INTO config_write_attempts
                (id, job_id, target_id, ap_id, lease_generation, intent_digest, started_at,
                 pre_push_id, pre_push_at, config_proof)
             VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?)",
        )
        .bind(attempt_id)
        .bind(lease.job_id)
        .bind(target_id)
        .bind(reserved_ap_id)
        .bind(lease.generation)
        .bind(fence.intent_digest)
        .bind(now.utc_ms)
        .bind(pre_push)
        .bind(pre_push.map(|_| now.utc_ms))
        .bind(proof)
        .execute(&mut *tx)
        .await?;
        sqlx::query(
            "UPDATE config_job_admission SET dispatch_target_id = ?, dispatch_audit_id = ?,
                 dispatch_window_start_date = ?, dispatch_window_cutoff_at = ?
             WHERE job_id = ?",
        )
        .bind(target_id)
        .bind(attempt_id)
        .bind(window_date)
        .bind(window_cutoff)
        .bind(lease.job_id)
        .execute(&mut *tx)
        .await?;
        tx.commit().await.map_err(QueueError::Commit)?;
        Ok(DispatchPermit {
            job: lease.job_id,
            target: target_id,
            attempt: attempt_id,
        })
    }

    async fn can_apply_after_dry_run(
        &self,
        store: &SecretStore,
        lease: &Lease,
        permit: &DispatchPermit,
        pre: &PrePush<'_>,
        read_clock: impl Fn() -> ClockReading,
    ) -> Result<bool, QueueError> {
        let _slot = store.slot_readers.read().await;
        let mut tx = self.pool.begin_with("BEGIN IMMEDIATE").await?;
        let now = read_clock();
        let Decision::Admit(window) =
            schedule::admission(&mut tx, lease.job_id, now.utc_ms).await?
        else {
            return Ok(false);
        };
        let cutoff: Option<i64> = sqlx::query_scalar(
            "SELECT dispatch_window_cutoff_at FROM config_job_admission
             WHERE job_id = ? AND cancelled_at IS NULL AND dispatch_window_start_date = ?",
        )
        .bind(lease.job_id)
        .bind(window.start_date.to_string())
        .fetch_optional(&mut *tx)
        .await?;
        let Some(cutoff) = cutoff else {
            return Ok(false);
        };
        if stop::stopped(&mut tx).await?
            || Self::pending_attempt(&mut tx, lease).await? != (permit.target, permit.attempt)
            || !tachyon::matches_inventory(&mut tx, permit.target, pre.target, pre.firmware).await?
        {
            return Ok(false);
        }
        let observed_at = jiff::Timestamp::from_millisecond(now.utc_ms)
            .map_err(|_| QueueError::TransitionRejected)?;
        let freshness = approval::check_permit(
            store,
            &mut tx,
            lease.job_id,
            permit.target,
            observed_at,
            Some((pre.firmware, pre.server)),
        )
        .await?;
        let ready = read_clock();
        let allowed = ready.utc_ms < cutoff.min(window.cutoff_utc_ms).min(freshness)
            && self.fence_is_live(&mut tx, lease, ready.monotonic).await?;
        tx.rollback().await?;
        Ok(allowed)
    }

    async fn record_preflight_hold(
        tx: &mut sqlx::Transaction<'_, sqlx::Sqlite>,
        lease: &Lease,
        now: i64,
    ) -> Result<(), QueueError> {
        let result = sqlx::query("UPDATE queue_jobs SET state = 'held', updated_at = ? WHERE id = ? AND state = 'claimed'")
            .bind(now)
            .bind(lease.job_id)
            .execute(&mut **tx)
            .await?;
        if result.rows_affected() != 1 {
            return Err(QueueError::TransitionRejected);
        }
        Self::release_site(tx, &lease.site_id).await?;
        Ok(())
    }

    async fn hold_before_dispatch(
        &self,
        lease: &Lease,
        clock: impl FnOnce() -> ClockReading,
    ) -> Result<(), QueueError> {
        let mut tx = self.pool.begin_with("BEGIN IMMEDIATE").await?;
        let now = clock();
        if !self.fence_is_live(&mut tx, lease, now.monotonic).await? {
            return Err(QueueError::TransitionRejected);
        }
        Self::record_preflight_hold(&mut tx, lease, now.utc_ms).await?;
        tx.commit().await.map_err(QueueError::Commit)?;
        self.retire_deadline(lease).await;
        Ok(())
    }

    async fn pending_attempt(
        conn: &mut SqliteConnection,
        lease: &Lease,
    ) -> Result<(i64, i64), QueueError> {
        sqlx::query_as(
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
        .fetch_optional(conn)
        .await?
        .ok_or(QueueError::TransitionRejected)
    }

    /// Commit the known result of the outstanding permit and release the lease.
    ///
    /// An active or recovery lease can finish during Stop. Remaining work
    /// requires a fresh claim and permit. Keep unknown effects in recovery.
    ///
    /// # Errors
    ///
    /// Rejects a stale fence or a mismatch with the observed target and attempt.
    /// A storage or audit error rolls back the result. Read back state on a commit error.
    pub(crate) async fn record_outcome(
        &self,
        lease: &Lease,
        observed_attempt: (i64, i64),
        outcome: AttemptOutcome,
        read_clock: impl Fn() -> ClockReading,
    ) -> Result<(), QueueError> {
        self.record_result(
            lease,
            observed_attempt,
            ResultEvidence::Known(outcome),
            read_clock,
        )
        .await
        .map(|_| ())
    }

    #[expect(
        clippy::too_many_lines,
        reason = "Commit result, snapshot and lease release together"
    )]
    async fn record_result(
        &self,
        lease: &Lease,
        observed_attempt: (i64, i64),
        evidence: ResultEvidence<'_>,
        read_clock: impl Fn() -> ClockReading,
    ) -> Result<bool, QueueError> {
        let _slot = match &evidence {
            ResultEvidence::Tachyon(post) => Some(post.store.slot_readers.read().await),
            ResultEvidence::Known(_) => None,
        };
        let mut tx = self.pool.begin_with("BEGIN IMMEDIATE").await?;
        let now = read_clock();
        let (target_id, attempt_id) = Self::pending_attempt(&mut tx, lease).await?;
        if (target_id, attempt_id) != observed_attempt
            || now.monotonic
                >= self
                    .lease_deadline(&lease.site_id, lease.generation)
                    .await?
        {
            return Err(QueueError::TransitionRejected);
        }

        let encrypted: Option<String> =
            sqlx::query_scalar("SELECT config_proof FROM config_write_attempts WHERE id = ?")
                .bind(attempt_id)
                .fetch_optional(&mut *tx)
                .await?
                .ok_or(QueueError::TransitionRejected)?;
        let (outcome, post_push, no_write) = match (evidence, encrypted) {
            (ResultEvidence::Tachyon(post), Some(encrypted)) => {
                let Some((snapshot, no_write)) =
                    tachyon::verify_readback(&mut tx, target_id, now.utc_ms, &encrypted, post)
                        .await?
                else {
                    return Ok(false);
                };
                (AttemptOutcome::Succeeded, Some(snapshot), no_write)
            }
            (ResultEvidence::Known(outcome), None) => (outcome, None, false),
            _ => return Err(QueueError::TransitionRejected),
        };
        let result = match outcome {
            AttemptOutcome::Succeeded => "succeeded",
            AttemptOutcome::Failed => "failed",
            AttemptOutcome::NoEffect => "no_effect",
        };
        let updated = sqlx::query(
            "UPDATE config_write_attempts SET finished_at = ?, outcome = ?, post_push_id = ?, post_push_at = ?
             WHERE id = ? AND job_id = ? AND target_id = ? AND outcome IS NULL",
        )
        .bind(now.utc_ms)
        .bind(result)
        .bind(post_push)
        .bind(post_push.map(|_| now.utc_ms))
        .bind(attempt_id)
        .bind(lease.job_id)
        .bind(target_id)
        .execute(&mut *tx)
        .await?;
        if updated.rows_affected() != 1 {
            return Err(QueueError::TransitionRejected);
        }

        if matches!(outcome, AttemptOutcome::Failed) {
            sqlx::query(
                "INSERT INTO config_failure_holds
                    (window_start_date, window_cutoff_at, job_id, device_id, failed_at, failure_code)
                 SELECT dispatch_window_start_date, dispatch_window_cutoff_at, job_id,
                        dispatch_target_id, ?, 'attempt_failed'
                 FROM config_job_admission WHERE job_id = ?
                 ON CONFLICT (window_start_date) DO NOTHING",
            )
            .bind(now.utc_ms)
            .bind(lease.job_id)
            .execute(&mut *tx)
            .await?;
        }

        let (remaining, cancelled): (i64, bool) = sqlx::query_as(
            "UPDATE config_job_admission SET dispatch_target_id = NULL, dispatch_audit_id = NULL,
                 dispatch_window_start_date = NULL, dispatch_window_cutoff_at = NULL,
                 target_ids = CASE WHEN ? THEN json_remove(target_ids, (
                     SELECT '$[' || key || ']' FROM json_each(target_ids) WHERE value = ?
                 )) ELSE target_ids END
             WHERE job_id = ? RETURNING json_array_length(target_ids), cancelled_at IS NOT NULL",
        )
        .bind(matches!(outcome, AttemptOutcome::Succeeded))
        .bind(target_id)
        .bind(lease.job_id)
        .fetch_one(&mut *tx)
        .await?;
        let state = match outcome {
            AttemptOutcome::Failed => "failed",
            AttemptOutcome::Succeeded if remaining == 0 => "done",
            AttemptOutcome::Succeeded | AttemptOutcome::NoEffect => "claimed",
        };
        let state = if state == "claimed" && (cancelled || stop::stopped(&mut tx).await?) {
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
        audit::record_attempt(
            &mut tx,
            lease.job_id,
            target_id,
            Some((attempt_id, result, no_write)),
        )
        .await?;
        if read_clock().monotonic
            >= self
                .lease_deadline(&lease.site_id, lease.generation)
                .await?
        {
            return Err(QueueError::TransitionRejected);
        }
        tx.commit().await.map_err(QueueError::Commit)?;
        self.retire_deadline(lease).await;
        Ok(true)
    }
}

async fn finish_capture(
    capture: sqlx::Transaction<'_, sqlx::Sqlite>,
    fresh_until_ms: Option<i64>,
    ready_ms: i64,
) -> sqlx::Result<bool> {
    if fresh_until_ms.is_none_or(|deadline| ready_ms >= deadline) {
        capture.rollback().await?;
        Ok(false)
    } else {
        capture.commit().await?;
        Ok(true)
    }
}

#[cfg(test)]
#[allow(
    clippy::unwrap_used,
    reason = "Test fixtures fail immediately on storage errors"
)]
mod tests {
    use super::*;

    async fn test_store() -> (
        tempfile::TempDir,
        crate::bootstrap::storage::Database,
        SecretStore,
    ) {
        let dir = tempfile::tempdir().unwrap();
        let database =
            crate::bootstrap::storage::Database::open(&dir.path().join("data/manager.db"))
                .await
                .unwrap();
        let store = SecretStore::open(
            database.pool().clone(),
            dir.path().join("keys"),
            dir.path().join("backups"),
        )
        .await
        .unwrap();
        let key = store.setup(false).await.unwrap();
        store
            .verify(&key, &crate::auth::Admin::for_test())
            .await
            .unwrap();
        (dir, database, store)
    }

    #[tokio::test]
    async fn tachyon_recovery_keeps_reservation_without_proof_of_the_outcome() {
        use crate::{
            admission::ClaimWriter,
            queue::LeaseRequest,
            read_contract::{ExpectedIdentity, Role, Target},
        };
        use serde_json::json;

        let (_dir, database, store) = test_store().await;
        let now = ClockReading {
            utc_ms: 1_000,
            monotonic: std::time::Instant::now(),
        };
        let request = LeaseRequest::new("recovery", now, 11_000).unwrap();
        let lease = request.lease("1", 1, 2);
        let identity = ExpectedIdentity {
            model: "TNA-301".into(),
            role: Role::Ap,
            verified_serial: Some("fixture-serial".into()),
        };
        let target = Target {
            address: "192.0.2.1:443".parse().unwrap(),
            approved_pin: Some([0; 32]),
            expected: &identity,
            deadline: lease.deadline.instant.into(),
        };
        let mut tx = database.pool().begin().await.unwrap();
        sqlx::raw_sql(
            "INSERT INTO sites (id, name) VALUES (1, 'test');
             INSERT INTO secret_versions VALUES ('fixture', 1, 'verified', 1, 'fixture');
             INSERT INTO devices (id, ip, site_id, vendor, model, role, secret_id, secret_version,
                                  verified_serial, firmware_version, pinned_fingerprint)
             VALUES (1, '192.0.2.1', 1, 'tachyon', 'TNA-301', 'ap', 'fixture', 1,
                     'fixture-serial', 'fixture-firmware', zeroblob(32));
             INSERT INTO audit_events (id, actor, request_id, action)
             VALUES (100, 'operator', 'test', 'write');
             INSERT INTO queue_jobs VALUES (1, 'config:test', '1', 'uncertain', 0, 0);
             INSERT INTO queue_site_leases VALUES ('1', 1, 'recovery', 11000, 2);
             INSERT INTO config_job_admission
                (job_id, actor_id, actor, request_id, intent_digest, intent_json, target_ids,
                 dispatch_target_id, dispatch_audit_id, dispatch_window_start_date,
                 dispatch_window_cutoff_at)
             VALUES (1, 1, 'operator', 'test', X'01', '{}', '[1]', 1, 100, '2020-12-09', 10000);",
        )
        .execute(&mut *tx)
        .await
        .unwrap();
        let firmware = "fixture-firmware";
        let baseline = json!({"services": {"ntp": {"servers": ["baseline.example"]}}});
        let desired = json!({"services": {"ntp": {"servers": ["desired.example"]}}});
        let pre = PrePush {
            target: &target,
            firmware,
            server: "desired.example",
            before: &baseline,
            desired: &desired,
        };
        let proof = tachyon::capture_proof(&store, &mut tx, &pre).await.unwrap();
        sqlx::query(
            "INSERT INTO config_write_attempts
                (id, job_id, target_id, ap_id, lease_generation, intent_digest, started_at, config_proof)
             VALUES (100, 1, 1, 1, 1, X'01', 1, ?)",
        )
        .bind(proof)
        .execute(&mut *tx)
        .await
        .unwrap();
        tx.commit().await.unwrap();

        let queue = Queue::new(database.pool().clone(), ClaimWriter, || now)
            .await
            .unwrap();
        let mut document = baseline.clone();
        document["extra"] = json!("unexpected");
        for document in [baseline, document] {
            let readback = ResultEvidence::Tachyon(PostPush {
                store: &store,
                target: &target,
                firmware,
                document,
            });
            assert!(
                !queue
                    .record_result(&lease, (1, 100), readback, || now)
                    .await
                    .unwrap()
            );
            assert_eq!(
                sqlx::query_scalar::<_, i64>(
                    "SELECT ap_id FROM config_write_attempts WHERE id = 100 AND outcome IS NULL"
                )
                .fetch_one(database.pool())
                .await
                .unwrap(),
                1
            );
        }
    }

    #[tokio::test]
    async fn stale_capture_rolls_back_config_backup_status() {
        let (_dir, database, store) = test_store().await;
        let mut tx = database.pool().begin().await.unwrap();
        sqlx::raw_sql(
            "INSERT INTO sites (id, name) VALUES (1, 'test');
             INSERT INTO secret_versions VALUES ('fixture', 1, 'verified', 1, 'fixture');
             INSERT INTO devices (id, ip, site_id, vendor, model, role, secret_id, secret_version)
             VALUES (1, '192.0.2.1', 1, 'tachyon', 'TNA-301', 'ap', 'fixture', 1);",
        )
        .execute(&mut *tx)
        .await
        .unwrap();
        let mut capture = tx.begin().await.unwrap();
        let mut export: serde_json::Value = serde_json::from_str(include_str!(
            "../../../tests/fixtures/tachyon/management_zone_dhcp.json"
        ))
        .unwrap();
        export["system"] = serde_json::json!({"users": [{"username": "fixture"}]});
        export["services"] = serde_json::json!({
            "snmp": {"enabled": false},
            "ntp": {"servers": ["time.example"]},
        });
        tachyon::snapshot(
            &store,
            &mut capture,
            1,
            999,
            export.as_object().unwrap().clone(),
        )
        .await
        .unwrap();
        let count = "SELECT count(*) FROM config_backup_status";
        assert_eq!(
            sqlx::query_scalar::<_, i64>(count)
                .fetch_one(&mut *capture)
                .await
                .unwrap(),
            1
        );

        assert!(!finish_capture(capture, Some(1_000), 1_000).await.unwrap());
        tx.commit().await.unwrap();
        assert_eq!(
            sqlx::query_scalar::<_, i64>(count)
                .fetch_one(database.pool())
                .await
                .unwrap(),
            0
        );
    }
}
