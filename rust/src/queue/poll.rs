use std::sync::Arc;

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
        if !self.read_permit_available(&mut tx, device, now).await? {
            tx.rollback().await?;
            return Ok(None);
        }
        let cycle = now.utc_ms.div_euclid(90_000);
        // Restore keeps its local history and clears the queue in the same transaction.
        let epoch: i64 = sqlx::query_scalar("SELECT coalesce(max(id), 0) FROM recovery_restores")
            .fetch_one(&mut *tx)
            .await?;
        let key = format!("poll:{device}:{revision}:{cycle}:{epoch}");
        let job_id = sqlx::query_scalar(
            "INSERT INTO queue_jobs (operation_key, site_id, state, created_at, updated_at)
             SELECT ?1, ?2, 'claimed', ?3, ?3
             FROM devices WHERE id = ?4 AND CAST(site_id AS TEXT) = ?2 AND poll_revision = ?5
               AND next_poll_at <= ?3 / 1000 AND pending_fingerprint IS NULL
               AND NOT EXISTS (SELECT 1 FROM queue_jobs
                   WHERE site_id = ?2 AND state IN ('claimed', 'dispatching', 'uncertain'))
             ON CONFLICT(operation_key) DO NOTHING RETURNING id",
        )
        .bind(&key)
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
        let mut lease = Self::grant_lease(&mut tx, site_id, job_id, request).await?;
        lease.deadline.poll_key = Some(Arc::from(key));
        self.remember_deadline(&lease, current).await;
        tx.commit().await.map_err(QueueError::Commit)?;
        Ok(Some(lease))
    }

    pub(super) async fn read_permit_available(
        &self,
        conn: &mut SqliteConnection,
        device: i64,
        now: ClockReading,
    ) -> Result<bool, QueueError> {
        let leases: Vec<(String, i64)> = sqlx::query_as(
            "SELECT l.site_id, l.generation FROM queue_site_leases l
             WHERE l.job_id IS NOT NULL AND (
                 EXISTS (SELECT 1 FROM queue_poll_jobs WHERE job_id = l.job_id AND device_id = ?)
                 OR EXISTS (SELECT 1 FROM queue_backup_jobs WHERE job_id = l.job_id AND device_id = ?)
             )",
        )
        .bind(device)
        .bind(device)
        .fetch_all(&mut *conn)
        .await?;
        for (site, generation) in leases {
            if now.monotonic < self.lease_deadline(&site, generation).await? {
                return Ok(false);
            }
            Self::retire_expired_read(conn, &site, now.utc_ms).await?;
        }
        Ok(true)
    }

    pub(super) async fn retire_expired_read(
        conn: &mut SqliteConnection,
        site: &str,
        now: i64,
    ) -> sqlx::Result<bool> {
        let retired: Option<(i64, bool)> = sqlx::query_as(
            "UPDATE queue_jobs SET state = 'failed', updated_at = ?
             WHERE id = (SELECT job_id FROM queue_site_leases WHERE site_id = ?)
               AND (id IN (SELECT job_id FROM queue_poll_jobs)
                    OR id IN (SELECT job_id FROM queue_backup_jobs))
             RETURNING id, id IN (SELECT job_id FROM queue_poll_jobs)",
        )
        .bind(now)
        .bind(site)
        .fetch_optional(&mut *conn)
        .await?;
        let Some((job, poll)) = retired else {
            return Ok(false);
        };
        Self::release_site(conn, site).await?;
        if poll {
            tracing::debug!(job, "poll.lease_expired");
        } else {
            tracing::debug!(job, "backup.lease_expired");
        }
        Ok(true)
    }
}

#[cfg_attr(
    not(test),
    expect(dead_code, reason = "The poll worker will call these services")
)]
impl<A: ClaimAudit> Queue<A> {
    pub(crate) async fn finish_poll(
        &self,
        conn: &mut SqliteConnection,
        lease: &Lease,
        device: i64,
        success: bool,
        read_clock: impl FnOnce() -> ClockReading,
    ) -> Result<Option<String>, QueueError> {
        let now = read_clock();
        if !self.fence_is_live(conn, lease, now.monotonic).await? {
            return Ok(None);
        }
        let key = sqlx::query_scalar(
            "UPDATE queue_jobs SET state = ?, updated_at = ?
             WHERE id = ? AND operation_key = ? AND state = 'claimed'
               AND EXISTS (SELECT 1 FROM queue_poll_jobs WHERE job_id = queue_jobs.id AND device_id = ?)
             RETURNING operation_key",
        )
        .bind(if success { "done" } else { "failed" })
        .bind(now.utc_ms)
        .bind(lease.job_id)
        .bind(lease.deadline.poll_key.as_deref())
        .bind(device)
        .fetch_optional(&mut *conn)
        .await?;
        if key.is_some() {
            Self::release_site(conn, &lease.site_id).await?;
        }
        Ok(key)
    }

    pub(crate) async fn poll_is_terminal(
        conn: &mut SqliteConnection,
        key: &str,
        device: i64,
    ) -> sqlx::Result<bool> {
        sqlx::query_scalar(
            "SELECT EXISTS(SELECT 1 FROM queue_jobs JOIN queue_poll_jobs ON id = job_id
             WHERE operation_key = ? AND device_id = ? AND state IN ('done', 'failed'))",
        )
        .bind(key)
        .bind(device)
        .fetch_one(conn)
        .await
    }

    pub(crate) async fn forget_poll(&self, lease: &Lease) {
        let mut deadlines = self.deadlines.lock().await;
        if let Some(site) = deadlines.get_mut(&lease.site_id) {
            if site.get(&lease.generation) == Some(&lease.deadline) {
                site.remove(&lease.generation);
            }
            if site.is_empty() {
                deadlines.remove(&lease.site_id);
            }
        }
    }
}
