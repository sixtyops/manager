use super::{
    AttemptOutcome, ClaimAudit, ClockReading, Lease, Queue, QueueError, ResultEvidence, audit,
    stop, tachyon,
};

impl<A: ClaimAudit> Queue<A> {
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
    pub(super) async fn record_result(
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
