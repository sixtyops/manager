use super::{ClaimAudit, ClockReading, Lease, MAX_QUEUED_JOBS, Queue, QueueError};
use crate::{
    audit::{self, Outcome},
    stop,
};
use sqlx::{SqliteConnection, SqlitePool};

/// Proof that Manager committed one dispatch intent for a target.
#[must_use]
#[non_exhaustive]
pub struct DispatchPermit {
    pub job_id: i64,
    pub target_id: i64,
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
        let Some((actor, request_id)) = sqlx::query_as::<_, (String, String)>(
            "SELECT a.actor, a.request_id FROM config_job_admission a
             JOIN queue_jobs j ON j.id = a.job_id
             JOIN queue_site_leases l ON l.job_id = j.id AND l.site_id = j.site_id
             JOIN devices d ON d.id = ?1 AND CAST(d.site_id AS TEXT) = j.site_id
             WHERE j.state = 'claimed' AND l.site_id = ?2 AND l.job_id = ?3
               AND l.owner = ?4 AND l.generation = ?5 AND l.expires_at = ?6
               AND EXISTS (SELECT 1 FROM json_each(a.target_ids) WHERE value = ?1)",
        )
        .bind(target_id)
        .bind(&lease.site_id)
        .bind(lease.job_id)
        .bind(&lease.owner)
        .bind(lease.generation)
        .bind(lease.expires_at)
        .fetch_optional(&mut *tx)
        .await?
        else {
            return Err(QueueError::TransitionRejected);
        };
        if !self
            .lease_is_live(&lease.site_id, lease.generation, now.monotonic)
            .await?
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
        sqlx::query_scalar::<_, i64>(
            "UPDATE config_job_admission SET dispatch_target_id = ? WHERE job_id = ? RETURNING job_id",
        )
        .bind(target_id)
        .bind(lease.job_id)
        .fetch_one(&mut *tx)
        .await?;
        audit::record(
            &mut tx,
            &actor,
            &request_id,
            "write",
            Some(lease.job_id),
            Outcome::Started,
        )
        .await?;
        tx.commit().await.map_err(QueueError::Commit)?;
        Ok(DispatchPermit {
            job_id: lease.job_id,
            target_id,
        })
    }
}
