//! Durable queue and site leases. Timestamps use UTC Unix milliseconds.

use std::{
    collections::HashMap,
    future::Future,
    time::{Duration, Instant},
};

use sqlx::{SqliteConnection, SqlitePool};
use tokio::sync::Mutex;

const MAX_QUEUED_JOBS: i64 = 10_000;

fn restore_deadline(expires_at: i64, now: ClockReading) -> Result<Instant, QueueError> {
    let remaining = Duration::from_millis(expires_at.max(now.utc_ms).abs_diff(now.utc_ms));
    now.monotonic
        .checked_add(remaining)
        .ok_or(QueueError::InvalidLease)
}

/// Records `lease.claimed` in the same SQLite transaction as the claim.
pub trait ClaimAudit {
    /// Insert one audit row on this connection. Use only database I/O.
    ///
    /// # Errors
    ///
    /// Return a database error if the insert fails. The queue rolls back the claim.
    fn record_claim(
        &self,
        connection: &mut SqliteConnection,
        claim: ClaimEvent<'_>,
    ) -> impl Future<Output = sqlx::Result<()>> + Send;
}

/// Safe fields for a lease claim audit row.
pub struct ClaimEvent<'a> {
    pub site_id: &'a str,
    pub job_id: i64,
    pub generation: i64,
    pub claimed_at: i64,
}

/// A UTC and monotonic clock reading taken together.
#[derive(Clone, Copy)]
pub struct ClockReading {
    pub utc_ms: i64,
    pub monotonic: Instant,
}

/// Keep the original request for claim readback after a commit error.
pub struct LeaseRequest<'a> {
    owner: &'a str,
    expires_at: i64,
    deadline: Instant,
}

impl<'a> LeaseRequest<'a> {
    /// Create a lease request with a fresh owner token and a monotonic deadline.
    ///
    /// # Errors
    ///
    /// Returns `InvalidLease` for an empty owner or an invalid lease duration.
    pub fn new(owner: &'a str, now: ClockReading, expires_at: i64) -> Result<Self, QueueError> {
        if owner.is_empty() || expires_at <= now.utc_ms {
            return Err(QueueError::InvalidLease);
        }
        let duration = Duration::from_millis(expires_at.abs_diff(now.utc_ms));
        let deadline = now
            .monotonic
            .checked_add(duration)
            .ok_or(QueueError::InvalidLease)?;
        Ok(Self {
            owner,
            expires_at,
            deadline,
        })
    }

    fn lease(&self, site_id: &str, job_id: i64, generation: i64) -> Lease {
        Lease {
            site_id: site_id.into(),
            job_id,
            owner: self.owner.into(),
            expires_at: self.expires_at,
            generation,
        }
    }
}

/// A fence for one job at one site. Only the queue issues leases.
pub struct Lease {
    site_id: String,
    job_id: i64,
    owner: String,
    expires_at: i64,
    generation: i64,
}

impl Lease {
    /// Return the durable job ID.
    #[must_use]
    pub fn job_id(&self) -> i64 {
        self.job_id
    }

    /// Return the lease expiry.
    #[must_use]
    pub fn expires_at(&self) -> i64 {
        self.expires_at
    }

    /// Return the site lease generation.
    #[must_use]
    pub fn generation(&self) -> i64 {
        self.generation
    }
}

/// The work permitted by the recorded state. Dispatch requires a committed transition.
pub enum Claim {
    Ready(Lease),
    Recover(Lease),
    DispatchRecorded(Lease),
}

/// A fenced job state change.
#[derive(Clone, Copy)]
pub enum Transition {
    /// Commit intent before the executor sends a device write.
    RecordDispatch,
    /// Release the site and require readback before a new write.
    RequireRecovery,
    /// Confirm that an earlier write had no effect and cannot take effect later.
    ConfirmNoEffect,
    /// Release a claim with no outstanding dispatch.
    Requeue,
    /// Record a known successful result.
    Complete,
    /// Record a known failed result.
    Fail,
}

#[derive(Debug, thiserror::Error)]
pub enum QueueError {
    #[error("Queue has reached its queued job limit")]
    Full,
    #[error("Lease requires an owner and a valid expiry in the future")]
    InvalidLease,
    #[error("Lease is stale or the job state rejects this transition")]
    TransitionRejected,
    #[error("Queue database operation failed")]
    Storage(#[from] sqlx::Error),
    #[error("Queue commit failed. Read back state before retrying")]
    Commit(#[source] sqlx::Error),
}

/// SQLite adapter for Manager's queue. Share one queue per database across workers.
pub struct Queue<A> {
    pool: SqlitePool,
    audit: A,
    deadlines: Mutex<HashMap<String, (i64, Instant)>>,
}

impl<A: ClaimAudit> Queue<A> {
    /// Restore lease deadlines at startup after the service applies migrations.
    ///
    /// Keep the pool's SQLite busy timeout at five seconds.
    ///
    /// # Errors
    ///
    /// Returns an error if SQLite cannot load leases or an expiry is out of range.
    pub async fn new(
        pool: SqlitePool,
        audit: A,
        read_clock: impl FnOnce() -> ClockReading,
    ) -> Result<Self, QueueError> {
        let leases = sqlx::query_as::<_, (String, i64, i64)>(
            "SELECT site_id, generation, expires_at FROM queue_site_leases WHERE job_id IS NOT NULL",
        )
        .fetch_all(&pool)
        .await?;
        let now = read_clock();
        let mut deadlines = HashMap::with_capacity(leases.len());
        for (site_id, generation, expires_at) in leases {
            deadlines.insert(site_id, (generation, restore_deadline(expires_at, now)?));
        }
        Ok(Self {
            pool,
            audit,
            deadlines: Mutex::new(deadlines),
        })
    }

    async fn lease_is_live(
        &self,
        site_id: &str,
        generation: i64,
        expires_at: i64,
        now: ClockReading,
    ) -> Result<bool, QueueError> {
        let mut deadlines = self.deadlines.lock().await;
        if let Some(&(current, deadline)) = deadlines.get(site_id)
            && current == generation
        {
            return Ok(now.monotonic < deadline);
        }
        let deadline = restore_deadline(expires_at, now)?;
        deadlines.insert(site_id.into(), (generation, deadline));
        Ok(now.monotonic < deadline)
    }

    /// Return the original job ID for a repeated operation key.
    ///
    /// # Errors
    ///
    /// Returns `Full` if queued jobs occupy all slots, or a database error.
    /// After `Commit`, use [`Self::job_id`] to check if the enqueue took effect.
    pub async fn enqueue(
        &self,
        operation_key: &str,
        site_id: &str,
        now: i64,
    ) -> Result<i64, QueueError> {
        let mut tx = self.pool.begin_with("BEGIN IMMEDIATE").await?;
        if let Some(job_id) =
            sqlx::query_scalar("SELECT id FROM queue_jobs WHERE operation_key = ?")
                .bind(operation_key)
                .fetch_optional(&mut *tx)
                .await?
        {
            tx.rollback().await?;
            return Ok(job_id);
        }

        let job_id = sqlx::query_scalar(
            "INSERT INTO queue_jobs (operation_key, site_id, state, created_at, updated_at)
             SELECT ?, ?, 'queued', ?, ? WHERE (
                 SELECT count(*) FROM queue_jobs WHERE state = 'queued'
             ) < ? RETURNING id",
        )
        .bind(operation_key)
        .bind(site_id)
        .bind(now)
        .bind(now)
        .bind(MAX_QUEUED_JOBS)
        .fetch_optional(&mut *tx)
        .await?
        .ok_or(QueueError::Full)?;
        tx.commit().await.map_err(QueueError::Commit)?;
        Ok(job_id)
    }

    /// Look up a committed job ID by operation key.
    ///
    /// # Errors
    ///
    /// Returns a storage error if the lookup fails.
    pub async fn job_id(&self, operation_key: &str) -> Result<Option<i64>, QueueError> {
        Ok(
            sqlx::query_scalar("SELECT id FROM queue_jobs WHERE operation_key = ?")
                .bind(operation_key)
                .fetch_optional(&self.pool)
                .await?,
        )
    }

    /// Claim work for one site. Recovery takes priority over queued jobs.
    ///
    /// Read both clocks after SQLite grants the write lock. After `Commit`, check
    /// [`Self::current_claim`] with the original request before acting. Returns `None` if
    /// the site has a current lease or has no work.
    ///
    /// # Errors
    ///
    /// Invalid leases, storage errors, and audit errors leave the prior queue state intact.
    pub async fn claim(
        &self,
        site_id: &str,
        request: &LeaseRequest<'_>,
        read_clock: impl FnOnce() -> ClockReading,
    ) -> Result<Option<Claim>, QueueError> {
        let mut tx = self.pool.begin_with("BEGIN IMMEDIATE").await?;
        let now = read_clock();
        if now.monotonic >= request.deadline {
            return Err(QueueError::InvalidLease);
        }
        let current = sqlx::query_as::<_, (i64, i64)>(
            "SELECT generation, expires_at FROM queue_site_leases
             WHERE site_id = ? AND job_id IS NOT NULL",
        )
        .bind(site_id)
        .fetch_optional(&mut *tx)
        .await?;
        if let Some((generation, expires_at)) = current
            && self
                .lease_is_live(site_id, generation, expires_at, now)
                .await?
        {
            tx.rollback().await?;
            return Ok(None);
        }
        let now = now.utc_ms;

        let candidate = sqlx::query_as::<_, (i64, String)>(
            "SELECT id, state FROM queue_jobs
             WHERE site_id = ? AND state IN ('queued', 'claimed', 'dispatching', 'uncertain')
             ORDER BY state = 'queued', id LIMIT 1",
        )
        .bind(site_id)
        .fetch_optional(&mut *tx)
        .await?;
        let Some((job_id, state)) = candidate else {
            tx.rollback().await?;
            return Ok(None);
        };

        let recover = matches!(state.as_str(), "dispatching" | "uncertain");
        let state = if recover { "uncertain" } else { "claimed" };
        sqlx::query("UPDATE queue_jobs SET state = ?, updated_at = ? WHERE id = ?")
            .bind(state)
            .bind(now)
            .bind(job_id)
            .execute(&mut *tx)
            .await?;

        let generation = sqlx::query_scalar(
            "INSERT INTO queue_site_leases (site_id, job_id, owner, expires_at, generation)
             VALUES (?, ?, ?, ?, 1)
             ON CONFLICT(site_id) DO UPDATE SET
                 job_id = excluded.job_id,
                 owner = excluded.owner,
                 expires_at = excluded.expires_at,
                 generation = queue_site_leases.generation + 1
             RETURNING generation",
        )
        .bind(site_id)
        .bind(job_id)
        .bind(request.owner)
        .bind(request.expires_at)
        .fetch_one(&mut *tx)
        .await?;
        self.audit
            .record_claim(
                &mut tx,
                ClaimEvent {
                    site_id,
                    job_id,
                    generation,
                    claimed_at: now,
                },
            )
            .await?;
        // Keep the deadline if the commit result is lost. Only a matching
        // SQLite generation can use it. Any previous lease has expired.
        self.deadlines
            .lock()
            .await
            .insert(site_id.into(), (generation, request.deadline));
        tx.commit().await.map_err(QueueError::Commit)?;
        tracing::info!(
            event = "lease.claimed",
            site_id,
            job_id,
            generation,
            stage = state
        );
        let lease = request.lease(site_id, job_id, generation);
        Ok(Some(if recover {
            Claim::Recover(lease)
        } else {
            Claim::Ready(lease)
        }))
    }

    /// Read a current claim with the original request and the queue's deadline.
    ///
    /// `DispatchRecorded` means a write can be outstanding. Require recovery
    /// before another dispatch. A read does not extend the lease.
    ///
    /// # Errors
    ///
    /// Returns an error if the lookup fails or the stored expiry is out of range.
    pub async fn current_claim(
        &self,
        site_id: &str,
        request: &LeaseRequest<'_>,
        read_clock: impl FnOnce() -> ClockReading,
    ) -> Result<Option<Claim>, QueueError> {
        // Hold the SQLite write lock while updating the cache so an older
        // generation cannot replace a deadline from a concurrent claim.
        let mut tx = self.pool.begin_with("BEGIN IMMEDIATE").await?;
        let row = sqlx::query_as::<_, (i64, i64, String)>(
            "SELECT job.id, lease.generation, job.state
             FROM queue_site_leases AS lease JOIN queue_jobs AS job ON job.id = lease.job_id
             WHERE lease.site_id = ? AND lease.owner = ? AND lease.expires_at = ?",
        )
        .bind(site_id)
        .bind(request.owner)
        .bind(request.expires_at)
        .fetch_optional(&mut *tx)
        .await?;

        let Some((job_id, generation, state)) = row else {
            tx.rollback().await?;
            return Ok(None);
        };
        let live = self
            .lease_is_live(site_id, generation, request.expires_at, read_clock())
            .await?;
        tx.rollback().await?;
        if !live {
            return Ok(None);
        }
        let lease = request.lease(site_id, job_id, generation);
        Ok(Some(match state.as_str() {
            "claimed" => Claim::Ready(lease),
            "dispatching" => Claim::DispatchRecorded(lease),
            _ => Claim::Recover(lease),
        }))
    }

    /// Apply a state change with the owner, generation, and expiry fence.
    ///
    /// Read both clocks after SQLite grants the write lock. Uncertain dispatch
    /// requires readback at the device. Requeue requires a free queue slot.
    ///
    /// # Errors
    ///
    /// Returns `TransitionRejected` if the fence or state fails, or an error if
    /// SQLite fails or the stored expiry is out of range. On a commit error,
    /// read back the claim before another dispatch.
    pub async fn transition(
        &self,
        lease: &Lease,
        read_clock: impl FnOnce() -> ClockReading,
        transition: Transition,
    ) -> Result<(), QueueError> {
        let (state, release) = match transition {
            Transition::RecordDispatch => ("dispatching", false),
            Transition::RequireRecovery => ("uncertain", true),
            Transition::ConfirmNoEffect => ("claimed", false),
            Transition::Requeue => ("queued", true),
            Transition::Complete => ("done", true),
            Transition::Fail => ("failed", true),
        };
        let mut tx = self.pool.begin_with("BEGIN IMMEDIATE").await?;
        let now = read_clock();
        let expires_at = sqlx::query_scalar(
            "SELECT expires_at FROM queue_site_leases
             WHERE site_id = ? AND job_id = ? AND owner = ? AND generation = ?",
        )
        .bind(&lease.site_id)
        .bind(lease.job_id)
        .bind(&lease.owner)
        .bind(lease.generation)
        .fetch_optional(&mut *tx)
        .await?
        .ok_or(QueueError::TransitionRejected)?;
        if !self
            .lease_is_live(&lease.site_id, lease.generation, expires_at, now)
            .await?
        {
            return Err(QueueError::TransitionRejected);
        }
        let result = sqlx::query(
            "UPDATE queue_jobs SET state = ?1, updated_at = ?2
             WHERE id = ?3 AND site_id = ?4
               AND CASE state
                   WHEN 'claimed' THEN ?1 IN ('dispatching', 'queued', 'done', 'failed')
                   WHEN 'dispatching' THEN ?1 IN ('uncertain', 'done', 'failed')
                   WHEN 'uncertain' THEN ?1 IN ('claimed', 'uncertain', 'done', 'failed')
               END
               AND (?1 != 'queued' OR (
                   SELECT count(*) FROM queue_jobs WHERE state = 'queued'
               ) < ?5)",
        )
        .bind(state)
        .bind(now.utc_ms)
        .bind(lease.job_id)
        .bind(&lease.site_id)
        .bind(MAX_QUEUED_JOBS)
        .execute(&mut *tx)
        .await?;
        if result.rows_affected() == 0 {
            return Err(QueueError::TransitionRejected);
        }
        if release {
            sqlx::query(
                "UPDATE queue_site_leases SET job_id = NULL, owner = NULL, expires_at = NULL
                 WHERE site_id = ?",
            )
            .bind(&lease.site_id)
            .execute(&mut *tx)
            .await?;
        }
        tx.commit().await.map_err(QueueError::Commit)?;
        if release {
            let mut deadlines = self.deadlines.lock().await;
            if deadlines
                .get(&lease.site_id)
                .is_some_and(|&(generation, _)| generation == lease.generation)
            {
                deadlines.remove(&lease.site_id);
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests;
