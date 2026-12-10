use serde_json::{Value, json};
use sqlx::SqliteConnection;

use super::{
    ClaimAudit, ClockReading, Credential, Queue, QueueError, ReadError, SecretStore, Target,
    matches_inventory, proof_cipher, proof_digest, read_with_deadline, snapshot,
};

#[derive(Debug, thiserror::Error)]
pub enum ReleaseError {
    #[error("The attempt is closed or its fence changed")]
    StaleFence,
    #[error("The attempt still has an active lease")]
    PendingWork,
    #[error("The AP readback differs from the attempt baseline")]
    BaselineMismatch,
    #[error("The full AP readback failed ({0:?})")]
    Readback(ReadError),
    #[error("The release database operation failed")]
    Storage(#[from] sqlx::Error),
    #[error(transparent)]
    Queue(#[from] QueueError),
}

#[derive(PartialEq, sqlx::FromRow)]
struct ReleaseFence {
    site_id: String,
    target_id: i64,
    generation: i64,
    lease_job: Option<i64>,
    owner: Option<String>,
    expires_at: Option<i64>,
    proof: String,
}

async fn release_fence(
    conn: &mut SqliteConnection,
    (job, attempt): (i64, i64),
) -> Result<ReleaseFence, ReleaseError> {
    sqlx::query_as(
        "SELECT j.site_id, w.target_id, l.generation, l.job_id AS lease_job,
                l.owner, l.expires_at, w.config_proof AS proof
         FROM queue_jobs j
         JOIN config_job_admission a ON a.job_id = j.id
         JOIN config_write_attempts w ON w.id = a.dispatch_audit_id AND w.job_id = j.id
                                     AND w.target_id = a.dispatch_target_id
         JOIN queue_site_leases l ON l.site_id = j.site_id
         WHERE j.id = ? AND w.id = ? AND w.outcome IS NULL AND w.config_proof IS NOT NULL
               AND j.state IN ('dispatching', 'uncertain')",
    )
    .bind(job)
    .bind(attempt)
    .fetch_optional(conn)
    .await?
    .ok_or(ReleaseError::StaleFence)
}

impl<A: ClaimAudit> Queue<A> {
    /// Close an open Tachyon attempt after the operator confirms that the AP
    /// has no pending config work. Call from a dedicated recovery process
    /// with no dispatch tasks. The queue directory lock excludes other processes.
    ///
    /// # Errors
    ///
    /// Refuses an active lease, stale fence, failed readback, or baseline
    /// mismatch. A storage error rolls back the release. Read back state
    /// before retrying after a commit error.
    #[expect(
        clippy::too_many_arguments,
        reason = "Keep the local actor, saved attempt and pinned device inputs explicit"
    )]
    pub async fn release_tachyon_no_effect(
        &self,
        store: &SecretStore,
        actor: &str,
        job_attempt: (i64, i64),
        target: &Target<'_>,
        credential: &Credential<'_>,
        firmware: &str,
        clock: impl Fn() -> ClockReading,
    ) -> Result<(), ReleaseError> {
        let mut conn = self.pool.acquire().await?;
        let fence = release_fence(&mut conn, job_attempt).await?;
        if let Some(lease_job) = fence.lease_job
            && (lease_job != job_attempt.0
                || clock().monotonic
                    < self
                        .lease_deadline(&fence.site_id, fence.generation)
                        .await?)
        {
            return Err(ReleaseError::PendingWork);
        }
        drop(conn);
        let document = read_with_deadline(target, credential, firmware)
            .await
            .map_err(ReleaseError::Readback)?;
        let digest = proof_digest(target, firmware, &document)?;
        let Value::Object(export) = document else {
            return Err(ReleaseError::BaselineMismatch);
        };

        let _slot = store.slot_readers.read().await;
        let mut tx = self.pool.begin_with("BEGIN IMMEDIATE").await?;
        if release_fence(&mut tx, job_attempt).await? != fence {
            return Err(ReleaseError::StaleFence);
        }
        let cipher = proof_cipher(store, &mut tx).await?;
        let proof = cipher
            .decrypt(&fence.proof)
            .map_err(|_| ReleaseError::BaselineMismatch)?;
        if !matches_inventory(&mut tx, fence.target_id, target, firmware).await? {
            return Err(ReleaseError::StaleFence);
        }
        let Some((_, [_, baseline @ ..])) = proof.split_first_chunk::<32>() else {
            return Err(ReleaseError::BaselineMismatch);
        };
        if baseline != digest {
            return Err(ReleaseError::BaselineMismatch);
        }
        let now = clock().utc_ms;
        let snapshot = snapshot(store, &mut tx, fence.target_id, now, export).await?;
        let (job, attempt) = job_attempt;
        sqlx::query(
            "UPDATE config_write_attempts SET outcome = 'no_effect', finished_at = ?,
                 post_push_id = ?, post_push_at = ? WHERE id = ?",
        )
        .bind(now)
        .bind(snapshot)
        .bind(now)
        .bind(attempt)
        .execute(&mut *tx)
        .await?;
        sqlx::query(
            "UPDATE config_job_admission SET dispatch_target_id = NULL, dispatch_audit_id = NULL,
                 dispatch_window_start_date = NULL, dispatch_window_cutoff_at = NULL WHERE job_id = ?",
        )
        .bind(job)
        .execute(&mut *tx)
        .await?;
        sqlx::query("UPDATE queue_jobs SET state = 'held', updated_at = ? WHERE id = ?")
            .bind(now)
            .bind(job)
            .execute(&mut *tx)
            .await?;
        Self::release_site(&mut tx, &fence.site_id).await?;
        sqlx::query(
            "INSERT INTO audit_events (actor, request_id, action, target, detail_json)
             VALUES (?, ?, 'write', ?, ?)",
        )
        .bind(actor)
        .bind(format!("release-no-effect-{attempt}"))
        .bind(job.to_string())
        .bind(json!({
            "result": "result", "outcome": "no_effect", "attempt_id": attempt,
            "target_id": fence.target_id, "reason": "operator_confirmed_no_pending_work_and_baseline_match",
        }).to_string())
        .execute(&mut *tx)
        .await?;
        tx.commit().await.map_err(QueueError::Commit)?;
        Ok(())
    }
}
