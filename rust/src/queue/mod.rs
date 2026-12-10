//! Durable queue and site leases. Timestamps use UTC Unix milliseconds.

use std::{
    collections::HashMap,
    fs::{File, TryLockError},
    future::Future,
    io,
    path::Path,
    sync::Arc,
    time::{Duration, Instant},
};

use sqlx::{SqliteConnection, SqlitePool};
use tokio::sync::Mutex;

pub(crate) mod backup;
pub(crate) mod poll;

use self::windows::{Admission, Decision, WindowError, WindowSettings};

#[path = "../windows/mod.rs"]
pub mod windows;

#[path = "../executor/permit.rs"]
mod permit;
pub use crate::admission::ClaimWriter;
pub use permit::{AttemptOutcome, DispatchFence, DispatchPermit};

pub(crate) const MAX_QUEUED_JOBS: i64 = 10_000;

fn restore_deadline(expires_at: i64, now: ClockReading) -> Result<Instant, QueueError> {
    let remaining = Duration::from_millis(expires_at.max(now.utc_ms).abs_diff(now.utc_ms));
    now.monotonic
        .checked_add(remaining)
        .ok_or(QueueError::InvalidLease)
}

async fn lock_data_directory(database_path: &Path) -> Result<File, QueueError> {
    let database_path = tokio::fs::canonicalize(database_path)
        .await
        .map_err(QueueError::DataDirectoryLock)?;
    let lock = tokio::fs::OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(false)
        .open(database_path.with_file_name(".manager-queue.lock"))
        .await
        .map_err(QueueError::DataDirectoryLock)?
        .into_std()
        .await;
    // Each open has its own file description, so flock also rejects another
    // adapter in this process. Keep the lock file in place across restarts.
    match lock.try_lock() {
        Ok(()) => Ok(lock),
        Err(TryLockError::WouldBlock) => Err(QueueError::AlreadyOpen),
        Err(TryLockError::Error(error)) => Err(QueueError::DataDirectoryLock(error)),
    }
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
            deadline: LeaseDeadline {
                instant: self.deadline,
                poll_key: None,
            },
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
    deadline: LeaseDeadline,
}

#[derive(Clone, PartialEq, Eq)]
struct LeaseDeadline {
    instant: Instant,
    poll_key: Option<Arc<str>>,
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

    /// Return the time left on the original monotonic deadline, or zero at expiry.
    #[must_use]
    pub fn remaining_budget(&self, now: Instant) -> Duration {
        self.deadline.instant.saturating_duration_since(now)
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

/// Result of claiming scheduled work for one site.
pub enum ScheduledClaim {
    /// A new start passed window admission and acquired a lease.
    Ready { lease: Lease, window: Admission },
    /// A prior dispatch requires readback, even after cutoff.
    Recover(Lease),
    /// Auto-Update is off or no weekdays are selected.
    Disabled,
    /// The next eligible start, in UTC Unix milliseconds.
    Deferred { next_start_utc_ms: i64 },
    /// The site has no work, a live lease, or a different job due to start.
    Unavailable,
}

/// A fenced job state change.
#[derive(Clone, Copy)]
pub enum Transition {
    /// Simulate dispatch for a queue test fixture.
    #[cfg(test)]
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
    #[error("The data directory already has an open queue")]
    AlreadyOpen,
    #[error("Cannot lock the queue data directory")]
    DataDirectoryLock(#[source] io::Error),
    #[error("The active lease has no monotonic deadline")]
    MissingDeadline,
    #[error("Queue has reached its queued job limit")]
    Full,
    #[error("Configuration writes require admission")]
    AdmissionRequired,
    #[error("Lease requires an owner and a valid expiry in the future")]
    InvalidLease,
    #[error("Lease is stale or the job state rejects this transition")]
    TransitionRejected,
    #[error(transparent)]
    Window(#[from] WindowError),
    #[error("Queue database operation failed")]
    Storage(#[from] sqlx::Error),
    #[error("Queue commit failed. Read back state before retrying")]
    Commit(#[source] sqlx::Error),
}

/// SQLite adapter for Manager's queue. Share one queue per database across workers.
pub struct Queue<A> {
    pool: SqlitePool,
    audit: A,
    deadlines: Mutex<HashMap<String, HashMap<i64, LeaseDeadline>>>,
    _directory_lock: File,
}

impl<A: ClaimAudit> Queue<A> {
    /// Lock the database directory and restore lease deadlines after migration.
    ///
    /// Use a file-backed pool with a five-second SQLite busy timeout.
    ///
    /// # Errors
    ///
    /// Returns an error if the directory cannot be locked, SQLite cannot load
    /// leases, or an expiry is out of range.
    pub async fn new(
        pool: SqlitePool,
        audit: A,
        read_clock: impl FnOnce() -> ClockReading,
    ) -> Result<Self, QueueError> {
        let directory_lock = lock_data_directory(pool.connect_options().get_filename()).await?;
        // Wait for any pending SQLite commit from the previous adapter.
        let mut tx = pool.begin_with("BEGIN IMMEDIATE").await?;
        let leases = sqlx::query_as::<_, (String, i64, i64, Option<String>)>(
            "SELECT lease.site_id, lease.generation, lease.expires_at,
                 CASE WHEN poll.job_id IS NOT NULL THEN job.operation_key END
             FROM queue_site_leases AS lease JOIN queue_jobs AS job ON job.id = lease.job_id
             LEFT JOIN queue_poll_jobs AS poll ON poll.job_id = job.id",
        )
        .fetch_all(&mut *tx)
        .await?;
        tx.rollback().await?;
        let now = read_clock();
        let mut deadlines = HashMap::with_capacity(leases.len());
        for (site_id, generation, expires_at, poll_key) in leases {
            deadlines.insert(
                site_id,
                HashMap::from([(
                    generation,
                    LeaseDeadline {
                        instant: restore_deadline(expires_at, now)?,
                        poll_key: poll_key.map(Arc::from),
                    },
                )]),
            );
        }
        Ok(Self {
            pool,
            audit,
            deadlines: Mutex::new(deadlines),
            _directory_lock: directory_lock,
        })
    }

    async fn lease_deadline(&self, site_id: &str, generation: i64) -> Result<Instant, QueueError> {
        self.deadlines
            .lock()
            .await
            .get(site_id)
            .and_then(|site| site.get(&generation))
            .map(|deadline| deadline.instant)
            .ok_or(QueueError::MissingDeadline)
    }

    /// Enqueue non-write work. Return the original job ID for a repeated key.
    ///
    /// # Errors
    ///
    /// Returns `AdmissionRequired` for a configuration operation key,
    /// `Full` if queued jobs occupy all slots, or a database error.
    /// After `Commit`, use [`Self::job_id`] to check if the enqueue took effect.
    pub async fn enqueue(
        &self,
        operation_key: &str,
        site_id: &str,
        now: i64,
    ) -> Result<i64, QueueError> {
        if operation_key.starts_with("config:") || operation_key.starts_with("backup:") {
            return Err(QueueError::AdmissionRequired);
        }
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
        let (claim, _) = self.claim_inner(site_id, request, read_clock, None).await?;
        Ok(claim)
    }

    /// Check scheduled admission and claim work in the same transaction.
    ///
    /// Pass the expected job ID with the latest settings and timing for that job.
    /// A new start requires the queue to select that job. Recovery can claim the
    /// selected job regardless of its ID or window.
    ///
    /// # Errors
    /// Returns an error if the settings, lease or database operation fails.
    /// After a commit error, use [`Self::current_claim`] before acting.
    pub async fn claim_scheduled(
        &self,
        site_id: &str,
        expected_job_id: i64,
        request: &LeaseRequest<'_>,
        read_clock: impl FnOnce() -> ClockReading,
        settings: &WindowSettings<'_>,
    ) -> Result<ScheduledClaim, QueueError> {
        let (claim, decision) = self
            .claim_inner(
                site_id,
                request,
                read_clock,
                Some((expected_job_id, settings)),
            )
            .await?;
        Ok(match (claim, decision) {
            (Some(Claim::Ready(lease)), Some(Decision::Admit(window))) => {
                ScheduledClaim::Ready { lease, window }
            }
            (Some(Claim::Recover(lease)), _) => ScheduledClaim::Recover(lease),
            (_, Some(Decision::Disabled)) => ScheduledClaim::Disabled,
            (_, Some(Decision::Wait { next_start_utc_ms })) => {
                ScheduledClaim::Deferred { next_start_utc_ms }
            }
            _ => ScheduledClaim::Unavailable,
        })
    }

    async fn next_claim_candidate(
        connection: &mut SqliteConnection,
        site_id: &str,
    ) -> sqlx::Result<Option<(i64, String)>> {
        sqlx::query_as(
            "SELECT id, state FROM queue_jobs
             WHERE site_id = ? AND NOT EXISTS (SELECT 1 FROM queue_poll_jobs WHERE job_id = queue_jobs.id)
               AND NOT EXISTS (SELECT 1 FROM queue_backup_jobs WHERE job_id = queue_jobs.id)
               AND state IN ('queued', 'claimed', 'dispatching', 'uncertain')
             ORDER BY state = 'queued', id LIMIT 1",
        )
        .bind(site_id)
        .fetch_optional(connection)
        .await
    }

    async fn available_site(
        &self,
        conn: &mut SqliteConnection,
        site_id: &str,
        request: &LeaseRequest<'_>,
        now: ClockReading,
    ) -> Result<Option<Option<i64>>, QueueError> {
        if now.monotonic >= request.deadline {
            return Err(QueueError::InvalidLease);
        }
        let current = sqlx::query_scalar(
            "SELECT generation FROM queue_site_leases
             WHERE site_id = ? AND job_id IS NOT NULL",
        )
        .bind(site_id)
        .fetch_optional(conn)
        .await?;
        if let Some(generation) = current
            && now.monotonic < self.lease_deadline(site_id, generation).await?
        {
            return Ok(None);
        }
        Ok(Some(current))
    }

    async fn claim_inner(
        &self,
        site_id: &str,
        request: &LeaseRequest<'_>,
        read_clock: impl FnOnce() -> ClockReading,
        scheduled: Option<(i64, &WindowSettings<'_>)>,
    ) -> Result<(Option<Claim>, Option<Decision>), QueueError> {
        let mut tx = self.pool.begin_with("BEGIN IMMEDIATE").await?;
        let now = read_clock();
        let Some(current) = self.available_site(&mut tx, site_id, request, now).await? else {
            tx.rollback().await?;
            return Ok((None, None));
        };
        let retired = if current.is_some() {
            Self::retire_expired_read(&mut tx, site_id, now.utc_ms).await?
        } else {
            false
        };
        let now = now.utc_ms;

        let Some((job_id, state)) = Self::next_claim_candidate(&mut tx, site_id).await? else {
            if retired {
                tx.commit().await.map_err(QueueError::Commit)?;
            } else {
                tx.rollback().await?;
            }
            return Ok((None, None));
        };

        let recover = matches!(state.as_str(), "dispatching" | "uncertain");
        let admission = match scheduled {
            Some((expected_job_id, settings)) if !recover => {
                if job_id != expected_job_id {
                    tx.rollback().await?;
                    return Ok((None, None));
                }
                Some(settings.admission(now)?)
            }
            _ => None,
        };
        if let Some(Decision::Disabled | Decision::Wait { .. }) = admission {
            tx.rollback().await?;
            return Ok((None, admission));
        }
        let state = if recover { "uncertain" } else { "claimed" };
        sqlx::query("UPDATE queue_jobs SET state = ?, updated_at = ? WHERE id = ?")
            .bind(state)
            .bind(now)
            .bind(job_id)
            .execute(&mut *tx)
            .await?;

        let lease = Self::grant_lease(&mut tx, site_id, job_id, request).await?;
        let generation = lease.generation;
        Self::store_claim_window(
            &mut tx,
            job_id,
            admission,
            scheduled.map(|(_, settings)| settings.ordinal),
        )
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
        self.remember_deadline(&lease, current).await;
        tx.commit().await.map_err(QueueError::Commit)?;
        tracing::info!(
            event = "lease.claimed",
            site_id,
            job_id,
            generation,
            stage = state
        );
        let claim = if recover {
            Claim::Recover(lease)
        } else {
            Claim::Ready(lease)
        };
        Ok((Some(claim), admission))
    }

    async fn grant_lease(
        conn: &mut SqliteConnection,
        site_id: &str,
        job_id: i64,
        request: &LeaseRequest<'_>,
    ) -> Result<Lease, QueueError> {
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
        .fetch_one(conn)
        .await?;
        Ok(request.lease(site_id, job_id, generation))
    }

    async fn remember_deadline(&self, lease: &Lease, current: Option<i64>) {
        // Keep both possible deadlines until SQLite confirms which generation
        // survived an interrupted commit.
        let mut deadlines = self.deadlines.lock().await;
        let site = deadlines.entry(lease.site_id.clone()).or_default();
        site.retain(|prior, _| Some(*prior) == current);
        site.insert(lease.generation, lease.deadline.clone());
    }

    /// Read a current claim with the original request and the queue's deadline.
    ///
    /// `DispatchRecorded` means a write can be outstanding. Require recovery
    /// before another dispatch. A read does not extend the lease.
    ///
    /// # Errors
    ///
    /// Returns an error if the lookup fails or an active lease has no deadline.
    pub async fn current_claim(
        &self,
        site_id: &str,
        request: &LeaseRequest<'_>,
        read_clock: impl FnOnce() -> ClockReading,
    ) -> Result<Option<Claim>, QueueError> {
        // Hold the SQLite write lock so the lease row and its deadline agree.
        let mut tx = self.pool.begin_with("BEGIN IMMEDIATE").await?;
        let row = sqlx::query_as::<_, (i64, i64, String)>(
            "SELECT job.id, lease.generation, job.state
             FROM queue_site_leases AS lease JOIN queue_jobs AS job ON job.id = lease.job_id
             WHERE lease.site_id = ? AND lease.owner = ? AND lease.expires_at = ?
               AND NOT EXISTS (SELECT 1 FROM queue_poll_jobs WHERE job_id = job.id)
               AND NOT EXISTS (SELECT 1 FROM queue_backup_jobs WHERE job_id = job.id)",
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
        let deadline = self.lease_deadline(site_id, generation).await?;
        let live = read_clock().monotonic < deadline;
        tx.rollback().await?;
        if !live {
            return Ok(None);
        }
        let mut lease = request.lease(site_id, job_id, generation);
        lease.deadline.instant = deadline;
        Ok(Some(match state.as_str() {
            "claimed" => Claim::Ready(lease),
            "dispatching" => Claim::DispatchRecorded(lease),
            _ => Claim::Recover(lease),
        }))
    }

    async fn fence_is_live(
        &self,
        conn: &mut SqliteConnection,
        lease: &Lease,
        now: Instant,
    ) -> Result<bool, QueueError> {
        let generation: Option<i64> = sqlx::query_scalar(
            "SELECT generation FROM queue_site_leases
             WHERE site_id = ? AND job_id = ? AND owner = ? AND generation = ?",
        )
        .bind(&lease.site_id)
        .bind(lease.job_id)
        .bind(&lease.owner)
        .bind(lease.generation)
        .fetch_optional(conn)
        .await?;
        match generation {
            Some(generation) => Ok(now < self.lease_deadline(&lease.site_id, generation).await?),
            None => Ok(false),
        }
    }

    async fn release_site(conn: &mut SqliteConnection, site: &str) -> sqlx::Result<()> {
        sqlx::query(
            "UPDATE queue_site_leases SET job_id = NULL, owner = NULL, expires_at = NULL
                 WHERE site_id = ?",
        )
        .bind(site)
        .execute(conn)
        .await?;
        Ok(())
    }

    /// Apply a state change with the owner, generation, and expiry fence.
    ///
    /// Read both clocks after SQLite grants the write lock. Uncertain dispatch
    /// requires readback at the device. Requeue requires a free queue slot.
    ///
    /// # Errors
    ///
    /// Returns `TransitionRejected` if the fence or state fails, or an error if
    /// SQLite fails or an active lease has no deadline. On a commit error,
    /// read back the claim before another dispatch.
    pub async fn transition(
        &self,
        lease: &Lease,
        read_clock: impl FnOnce() -> ClockReading,
        transition: Transition,
    ) -> Result<(), QueueError> {
        let (state, release) = match transition {
            #[cfg(test)]
            Transition::RecordDispatch => ("dispatching", false),
            Transition::RequireRecovery => ("uncertain", true),
            Transition::ConfirmNoEffect => ("claimed", false),
            Transition::Requeue => ("queued", true),
            Transition::Complete => ("done", true),
            Transition::Fail => ("failed", true),
        };
        let mut tx = self.pool.begin_with("BEGIN IMMEDIATE").await?;
        let now = read_clock();
        if !self.fence_is_live(&mut tx, lease, now.monotonic).await? {
            return Err(QueueError::TransitionRejected);
        }
        let result = sqlx::query(
            "UPDATE queue_jobs SET state = ?1, updated_at = ?2
             WHERE id = ?3 AND site_id = ?4 AND NOT EXISTS (SELECT 1 FROM queue_poll_jobs WHERE job_id = queue_jobs.id)
               AND NOT EXISTS (SELECT 1 FROM queue_backup_jobs WHERE job_id = queue_jobs.id)
               AND CASE state
                   WHEN 'claimed' THEN ?1 IN ('dispatching', 'queued', 'uncertain', 'done', 'failed')
                   WHEN 'dispatching' THEN ?1 IN ('uncertain', 'done', 'failed')
                   WHEN 'uncertain' THEN ?1 IN ('claimed', 'uncertain', 'done', 'failed')
               END
               AND (?1 = 'uncertain' OR (
                   operation_key NOT GLOB 'config:*'
                   AND NOT EXISTS (SELECT 1 FROM config_job_admission WHERE job_id = ?3)
               ))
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
            Self::release_site(&mut tx, &lease.site_id).await?;
        }
        tx.commit().await.map_err(QueueError::Commit)?;
        if release {
            self.retire_deadline(lease).await;
        }
        Ok(())
    }

    async fn retire_deadline(&self, lease: &Lease) {
        let mut deadlines = self.deadlines.lock().await;
        if deadlines
            .get(&lease.site_id)
            .is_some_and(|site| site.get(&lease.generation) == Some(&lease.deadline))
        {
            deadlines.remove(&lease.site_id);
        }
    }
}

#[cfg(test)]
mod tests;
