use sqlx::SqliteConnection;

use super::{ClaimAudit, ClaimEvent, ClockReading, Lease, LeaseRequest, Queue, QueueError};

pub(crate) struct PollAudit;

impl ClaimAudit for PollAudit {
    async fn record_claim(
        &self,
        conn: &mut SqliteConnection,
        claim: ClaimEvent<'_>,
    ) -> sqlx::Result<()> {
        sqlx::query(
            "INSERT INTO audit_events (request_id, action, target)
             VALUES (lower(hex(randomblob(16))), 'lease.claimed', ?)",
        )
        .bind(claim.job_id.to_string())
        .execute(conn)
        .await?;
        Ok(())
    }
}

impl<A: ClaimAudit> Queue<A> {
    pub(crate) async fn claim_poll(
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
            return Ok(None);
        };
        self.retire_expired_poll(&mut tx, site_id, now.utc_ms)
            .await?;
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
            tx.commit().await.map_err(QueueError::Commit)?;
            return Ok(None);
        };
        sqlx::query("INSERT INTO queue_poll_jobs (job_id, device_id) VALUES (?, ?)")
            .bind(job_id)
            .bind(device)
            .execute(&mut *tx)
            .await?;
        let lease = self
            .grant_lease(&mut tx, site_id, job_id, request, current)
            .await?;
        tx.commit().await.map_err(QueueError::Commit)?;
        Ok(Some(lease))
    }

    pub(super) async fn retire_expired_poll(
        &self,
        conn: &mut SqliteConnection,
        site: &str,
        now: i64,
    ) -> sqlx::Result<()> {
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
        }
        Ok(())
    }

    pub(crate) async fn finish_poll(
        &self,
        conn: &mut SqliteConnection,
        lease: &Lease,
        device: i64,
        success: bool,
        now: ClockReading,
    ) -> Result<bool, QueueError> {
        if !self.fence_is_live(conn, lease, now.monotonic).await? {
            return Ok(false);
        }
        let result = sqlx::query(
            "UPDATE queue_jobs SET state = ?, updated_at = ?
             WHERE id = ? AND state = 'claimed'
             AND EXISTS (SELECT 1 FROM queue_poll_jobs WHERE job_id = queue_jobs.id AND device_id = ?)",
        )
        .bind(if success { "done" } else { "failed" })
        .bind(now.utc_ms)
        .bind(lease.job_id)
        .bind(device)
        .execute(&mut *conn)
        .await?;
        if result.rows_affected() != 1 {
            return Ok(false);
        }
        Self::release_site(conn, &lease.site_id).await?;
        Ok(true)
    }

    pub(crate) async fn forget_poll(&self, lease: &Lease) {
        let mut deadlines = self.deadlines.lock().await;
        if let Some(site) = deadlines.get_mut(&lease.site_id) {
            site.remove(&lease.generation);
            if site.is_empty() {
                deadlines.remove(&lease.site_id);
            }
        }
    }

    pub(crate) async fn prune_polls(&self, now: i64) -> sqlx::Result<()> {
        sqlx::query(
            "DELETE FROM queue_jobs WHERE id IN (
                SELECT id FROM queue_jobs JOIN queue_poll_jobs ON job_id = id
                WHERE updated_at < ? AND state IN ('done', 'failed')
                ORDER BY updated_at LIMIT 256
             )",
        )
        .bind(now - 180_000)
        .execute(&self.pool)
        .await?;
        Ok(())
    }
}
