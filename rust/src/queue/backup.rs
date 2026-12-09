use sqlx::SqliteConnection;

use super::{ClaimAudit, ClaimEvent, ClockReading, Lease, LeaseRequest, Queue, QueueError};

pub(crate) struct SqliteClaimAudit;

impl ClaimAudit for SqliteClaimAudit {
    async fn record_claim(
        &self,
        conn: &mut SqliteConnection,
        claim: ClaimEvent<'_>,
    ) -> sqlx::Result<()> {
        sqlx::query(
            "INSERT INTO audit_events (request_id, action, target, detail_json)
             VALUES (lower(hex(randomblob(16))), 'lease.claimed', ?,
                     json_object('site_id', ?, 'generation', ?, 'write_performed', json('false')))",
        )
        .bind(claim.job_id)
        .bind(claim.site_id)
        .bind(claim.generation)
        .execute(conn)
        .await?;
        Ok(())
    }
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
        let mut tx = self.pool.begin_with("BEGIN IMMEDIATE").await?;
        let now = read_clock();
        let Some(current) = self.available_site(&mut tx, site, request, now).await? else {
            return Ok(None);
        };
        let prior: Option<(String, i64)> = sqlx::query_as(
            "SELECT l.site_id, l.generation FROM queue_site_leases AS l
             JOIN queue_backup_jobs AS b USING (job_id)
             JOIN queue_jobs AS j ON j.id = b.job_id
             WHERE j.operation_key = ? AND l.site_id != ?",
        )
        .bind(key)
        .bind(site)
        .fetch_optional(&mut *tx)
        .await?;
        if let Some((former_site, generation)) = prior
            && now.monotonic >= self.lease_deadline(&former_site, generation).await?
        {
            Self::retire_expired_backup(&mut tx, &former_site).await?;
        }
        if current.is_some() {
            Self::retire_expired_read(&mut tx, site, now.utc_ms).await?;
        }
        let job = sqlx::query_scalar(
            "INSERT INTO queue_jobs (operation_key, site_id, state, created_at, updated_at)
             SELECT ?1, ?2, 'claimed', ?3, ?3 FROM devices
             WHERE id = ?4 AND CAST(site_id AS TEXT) = ?2
               AND NOT EXISTS (SELECT 1 FROM queue_jobs WHERE site_id = ?2
                               AND state IN ('claimed', 'dispatching', 'uncertain'))
             ON CONFLICT(operation_key) DO NOTHING RETURNING id",
        )
        .bind(key)
        .bind(site)
        .bind(now.utc_ms)
        .bind(device)
        .fetch_optional(&mut *tx)
        .await?;
        let Some(job_id) = job else {
            return Ok(None);
        };
        sqlx::query("INSERT INTO queue_backup_jobs (job_id, device_id) VALUES (?, ?)")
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

    pub(crate) async fn backup_result(
        &self,
        key: &str,
    ) -> Result<Option<Option<String>>, QueueError> {
        Ok(sqlx::query_scalar(
            "SELECT result FROM queue_backup_jobs JOIN queue_jobs ON id = job_id
             WHERE operation_key = ?",
        )
        .bind(key)
        .fetch_optional(&self.pool)
        .await?)
    }

    pub(crate) async fn finish_backup(
        &self,
        conn: &mut SqliteConnection,
        lease: &Lease,
        result: &str,
        success: bool,
        now: ClockReading,
    ) -> Result<(), QueueError> {
        if !self.fence_is_live(conn, lease, now.monotonic).await? {
            return Err(QueueError::TransitionRejected);
        }
        let updated = sqlx::query(
            "UPDATE queue_backup_jobs SET result = ? WHERE job_id = ? AND result IS NULL",
        )
        .bind(result)
        .bind(lease.job_id)
        .execute(&mut *conn)
        .await?;
        if updated.rows_affected() != 1 {
            return Err(QueueError::TransitionRejected);
        }
        sqlx::query("UPDATE queue_jobs SET state = ?, updated_at = ? WHERE id = ?")
            .bind(if success { "done" } else { "failed" })
            .bind(now.utc_ms)
            .bind(lease.job_id)
            .execute(&mut *conn)
            .await?;
        Self::release_site(conn, &lease.site_id).await?;
        Ok(())
    }

    pub(super) async fn retire_expired_backup(
        conn: &mut SqliteConnection,
        site: &str,
    ) -> sqlx::Result<bool> {
        let job: Option<i64> = sqlx::query_scalar(
            "SELECT job_id FROM queue_site_leases JOIN queue_backup_jobs USING (job_id)
             WHERE site_id = ? AND result IS NULL",
        )
        .bind(site)
        .fetch_optional(&mut *conn)
        .await?;
        let Some(job) = job else { return Ok(false) };
        Self::release_site(conn, site).await?;
        sqlx::query("DELETE FROM queue_jobs WHERE id = ?")
            .bind(job)
            .execute(conn)
            .await?;
        Ok(true)
    }
}
