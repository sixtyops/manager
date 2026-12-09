use sqlx::SqliteConnection;

use super::{ClaimAudit, ClockReading, Lease, LeaseRequest, Queue, QueueError};

impl<A: ClaimAudit> Queue<A> {
    /// Claim a due device poll and acquire its site lease.
    ///
    /// Returns `None` if the device snapshot is stale, the poll already exists
    /// for this cycle, or a live lease or outstanding write blocks the site.
    /// Read both clocks after SQLite grants the write lock.
    ///
    /// # Errors
    /// Returns an error if the lease expired or SQLite fails. After a commit
    /// error, read back the poll job by operation key before retrying.
    pub async fn claim_poll(
        &self,
        device: i64,
        revision: i64,
        site_id: &str,
        request: &LeaseRequest<'_>,
        read_clock: impl FnOnce() -> ClockReading,
    ) -> Result<Option<Lease>, QueueError> {
        let mut tx = self.pool.begin_with("BEGIN IMMEDIATE").await?;
        let now = read_clock();
        let Some(current) = self.available_site(&mut tx, site_id, request, now).await? else {
            tx.rollback().await?;
            return Ok(None);
        };
        let retired = if current.is_some() {
            Self::retire_expired_read(&mut tx, site_id, now.utc_ms).await?
        } else {
            false
        };
        let cycle = now.utc_ms.div_euclid(90_000);
        let key = format!("poll:{device}:{revision}:{cycle}");
        let job_id = sqlx::query_scalar(
            "INSERT INTO queue_jobs (operation_key, site_id, state, created_at, updated_at)
             SELECT ?1, ?2, 'claimed', ?3, ?3
             FROM devices WHERE id = ?4 AND CAST(site_id AS TEXT) = ?2 AND poll_revision = ?5
               AND next_poll_at <= ?3 / 1000 AND pending_fingerprint IS NULL
               AND NOT EXISTS (SELECT 1 FROM queue_jobs
                   WHERE site_id = ?2 AND state IN ('claimed', 'dispatching', 'uncertain'))
             ON CONFLICT(operation_key) DO NOTHING RETURNING id",
        )
        .bind(key)
        .bind(site_id)
        .bind(now.utc_ms)
        .bind(device)
        .bind(revision)
        .fetch_optional(&mut *tx)
        .await?;
        let Some(job_id) = job_id else {
            if retired {
                tx.commit().await.map_err(QueueError::Commit)?;
            } else {
                tx.rollback().await?;
            }
            return Ok(None);
        };
        sqlx::query("INSERT INTO queue_poll_jobs (job_id, device_id) VALUES (?, ?)")
            .bind(job_id)
            .bind(device)
            .execute(&mut *tx)
            .await?;
        let lease = Self::grant_lease(&mut tx, site_id, job_id, request).await?;
        self.remember_deadline(&lease, current).await;
        tx.commit().await.map_err(QueueError::Commit)?;
        Ok(Some(lease))
    }

    pub(super) async fn retire_expired_read(
        conn: &mut SqliteConnection,
        site: &str,
        now: i64,
    ) -> sqlx::Result<bool> {
        if Self::retire_expired_backup(conn, site).await? {
            return Ok(true);
        }
        Self::retire_expired_poll(conn, site, now).await
    }

    async fn retire_expired_poll(
        conn: &mut SqliteConnection,
        site: &str,
        now: i64,
    ) -> sqlx::Result<bool> {
        if let Some(job) = sqlx::query_scalar::<_, i64>(
            "UPDATE queue_jobs SET state = 'failed', updated_at = ?
             WHERE id = (SELECT job_id FROM queue_site_leases WHERE site_id = ?)
               AND id IN (SELECT job_id FROM queue_poll_jobs) RETURNING id",
        )
        .bind(now)
        .bind(site)
        .fetch_optional(&mut *conn)
        .await?
        {
            Self::release_site(conn, site).await?;
            tracing::debug!(job, "poll.lease_expired");
            return Ok(true);
        }
        Ok(false)
    }
}
