use std::{sync::Arc, time::Instant};

use sqlx::SqliteConnection;

use crate::devices::registry::SUPPORTED_MODELS;
use crate::read_contract::Role;

use super::{ClaimAudit, ClockReading, Lease, LeaseRequest, Queue, QueueError};

const POLL_OPERATION_KEY_CYCLE_MS: i64 = 88_000;

fn poll_operation_cycle(now_utc_ms: i64) -> i64 {
    now_utc_ms.div_euclid(POLL_OPERATION_KEY_CYCLE_MS)
}

/// Poll eligibility, generated once from the model registry: one clause per
/// vendor and role set, the `unknown` discovery placeholder, and every role
/// the registry knows. Register a model or role there; do not edit this.
fn poll_eligibility() -> &'static str {
    static SQL: std::sync::OnceLock<String> = std::sync::OnceLock::new();
    SQL.get_or_init(|| {
        let key_list = |keys: Vec<&str>| {
            keys.iter()
                .map(|key| format!("'{key}'"))
                .collect::<Vec<_>>()
                .join(", ")
        };
        let mut groups: Vec<(&str, &[Role], Vec<&str>)> = Vec::new();
        for spec in SUPPORTED_MODELS {
            match groups
                .iter_mut()
                .find(|(vendor, roles, _)| *vendor == spec.vendor.as_str() && *roles == spec.roles)
            {
                Some((_, _, models)) => models.push(spec.model),
                None => groups.push((spec.vendor.as_str(), spec.roles, vec![spec.model])),
            }
        }
        let mut clauses = groups
            .iter()
            .map(|(vendor, roles, models)| {
                format!(
                    "(vendor = '{vendor}' COLLATE NOCASE AND model COLLATE NOCASE IN ({}) AND role IN ({}))",
                    key_list(models.clone()),
                    key_list(roles.iter().map(|role| role.key()).collect()),
                )
            })
            .collect::<Vec<_>>();
        clauses.push(
            "(vendor = 'unknown' COLLATE NOCASE AND model = 'unknown' COLLATE NOCASE)".to_owned(),
        );
        let all_roles = Role::ALL
            .into_iter()
            .filter(|role| SUPPORTED_MODELS.iter().any(|spec| spec.roles.contains(role)))
            .map(Role::key)
            .collect();
        format!("({}) AND role IN ({})", clauses.join(" OR "), key_list(all_roles))
    })
}

/// Wrap `before` and `after` around the generated poll eligibility filter.
/// Callers pass literals and the filter comes from registry constants, so the
/// string holds no external input.
pub(crate) fn poll_sql(before: &str, after: &str) -> sqlx::AssertSqlSafe<String> {
    sqlx::AssertSqlSafe(format!("{before}{}{after}", poll_eligibility()))
}

pub(crate) enum PollClaim {
    Skipped,
    SiteBusy,
    Ready(Lease),
    Unconfirmed(Lease, sqlx::Error),
}

impl<A: ClaimAudit> Queue<A> {
    /// Claim a due device poll and acquire its site lease.
    ///
    /// Returns `None` if the device snapshot is stale, the poll already exists
    /// for this cycle, or a live lease or outstanding write blocks the site.
    /// Read both clocks after SQLite grants the write lock.
    ///
    /// # Errors
    /// Returns an error if the lease expired or SQLite rejects the claim.
    /// If the claim commit and its readback fail, the commit remains uncertain.
    pub async fn claim_poll(
        &self,
        device: i64,
        revision: i64,
        site_id: &str,
        request: &LeaseRequest<'_>,
        read_clock: impl FnOnce() -> ClockReading,
    ) -> Result<Option<Lease>, QueueError> {
        match self
            .try_claim_poll(device, revision, site_id, request, read_clock)
            .await?
        {
            PollClaim::Skipped | PollClaim::SiteBusy => Ok(None),
            PollClaim::Ready(lease) => Ok(Some(lease)),
            PollClaim::Unconfirmed(lease, source) => {
                match self.read_poll_claim(device, revision, &lease).await {
                    Ok(None) => self.forget_poll(&lease).await,
                    Ok(Some(current)) => {
                        return Ok(
                            (current && !lease.remaining_budget(Instant::now()).is_zero())
                                .then_some(lease),
                        );
                    }
                    Err(_) => {}
                }
                Err(QueueError::Commit(source))
            }
        }
    }

    pub(crate) async fn try_claim_poll(
        &self,
        device: i64,
        revision: i64,
        site_id: &str,
        request: &LeaseRequest<'_>,
        read_clock: impl FnOnce() -> ClockReading,
    ) -> Result<PollClaim, QueueError> {
        let mut tx = self.pool.begin_with("BEGIN IMMEDIATE").await?;
        let now = read_clock();
        let Some(current) = self.available_site(&mut tx, site_id, request, now).await? else {
            tx.rollback().await?;
            return Ok(PollClaim::SiteBusy);
        };
        // Yield the site to armed work while Global Stop is inactive.
        if super::yield_guard::should_yield_to_armed_write(&mut tx, site_id).await? {
            tx.rollback().await?;
            return Ok(PollClaim::SiteBusy);
        }
        let retired = if current.is_some() {
            Self::retire_expired_read(&mut tx, site_id, now.utc_ms).await?
        } else {
            false
        };
        if !self.read_permit_available(&mut tx, device, now).await? {
            tx.rollback().await?;
            return Ok(PollClaim::Skipped);
        }
        let cycle = poll_operation_cycle(now.utc_ms);
        // Restore keeps its local history and clears the queue in the same transaction.
        let epoch: i64 = sqlx::query_scalar("SELECT coalesce(max(id), 0) FROM recovery_restores")
            .fetch_one(&mut *tx)
            .await?;
        let key = format!("poll:{device}:{revision}:{cycle}:{epoch}");
        let sql = poll_sql(
            "INSERT INTO queue_jobs (operation_key, site_id, state, created_at, updated_at)
             SELECT ?1, ?2, 'claimed', ?3, ?3
             FROM devices WHERE id = ?4 AND CAST(site_id AS TEXT) = ?2 AND poll_revision = ?5
               AND ",
            " AND next_poll_at <= ?3 / 1000 AND pending_fingerprint IS NULL
               AND NOT EXISTS (SELECT 1 FROM queue_jobs
                   WHERE site_id = ?2 AND state IN ('claimed', 'dispatching', 'uncertain'))
             ON CONFLICT(operation_key) DO NOTHING RETURNING id",
        );
        let job_id = sqlx::query_scalar(sql)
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
            return Ok(PollClaim::Skipped);
        };
        sqlx::query("INSERT INTO queue_poll_jobs (job_id, device_id) VALUES (?, ?)")
            .bind(job_id)
            .bind(device)
            .execute(&mut *tx)
            .await?;
        let mut lease = Self::grant_lease(&mut tx, site_id, job_id, request).await?;
        lease.deadline.poll_key = Some(Arc::from(key));
        self.remember_deadline(&lease, current).await;
        Ok(match tx.commit().await {
            Ok(()) => PollClaim::Ready(lease),
            Err(source) => PollClaim::Unconfirmed(lease, source),
        })
    }

    pub(crate) async fn read_poll_claim(
        &self,
        device: i64,
        revision: i64,
        lease: &Lease,
    ) -> sqlx::Result<Option<bool>> {
        sqlx::query_scalar(
            "SELECT EXISTS(SELECT 1 FROM devices d WHERE d.id = p.device_id
                AND d.poll_revision = ?1 AND CAST(d.site_id AS TEXT) = l.site_id)
             FROM queue_poll_jobs p JOIN queue_jobs j ON j.id = p.job_id
             JOIN queue_site_leases l ON l.job_id = j.id AND l.site_id = j.site_id
             WHERE p.device_id = ?2 AND j.operation_key = ?3 AND j.state = 'claimed'
               AND l.site_id = ?4 AND l.generation = ?5 AND l.owner = ?6 AND l.expires_at = ?7",
        )
        .bind(revision)
        .bind(device)
        .bind(lease.deadline.poll_key.as_deref())
        .bind(&lease.site_id)
        .bind(lease.generation)
        .bind(&lease.owner)
        .bind(lease.expires_at)
        .fetch_optional(&self.pool)
        .await
    }

    pub(crate) async fn prune_polls(&self, now: ClockReading) -> Result<(), QueueError> {
        let mut tx = self.pool.begin_with("BEGIN IMMEDIATE").await?;
        let claims: Vec<(String, i64, String)> = sqlx::query_as(
            "SELECT l.site_id, l.generation, j.operation_key FROM queue_site_leases l
             JOIN queue_poll_jobs p ON p.job_id = l.job_id JOIN queue_jobs j ON j.id = p.job_id
             ORDER BY l.expires_at LIMIT 16",
        )
        .fetch_all(&mut *tx)
        .await?;
        let mut retired = Vec::new();
        for (site, generation, key) in claims {
            if now.monotonic >= self.lease_deadline(&site, generation).await? {
                Self::retire_expired_read(&mut tx, &site, now.utc_ms).await?;
                retired.push((site, generation, key));
            }
        }
        sqlx::query(
            "DELETE FROM queue_jobs WHERE id IN (
                SELECT id FROM queue_jobs JOIN queue_poll_jobs ON job_id = id
                WHERE updated_at < ? AND state IN ('done', 'failed')
                ORDER BY updated_at LIMIT 256
             )",
        )
        .bind(now.utc_ms.saturating_sub(180_000))
        .execute(&mut *tx)
        .await?;
        tx.commit().await.map_err(QueueError::Commit)?;
        for (site, generation, key) in retired {
            self.forget_poll_key(&site, generation, &key).await;
        }
        Ok(())
    }

    pub(super) async fn read_permit_available(
        &self,
        conn: &mut SqliteConnection,
        device: i64,
        now: ClockReading,
    ) -> Result<bool, QueueError> {
        // Block reads during an active flash or interrupted write, even if the device moved sites.
        if sqlx::query_scalar::<_, bool>(
            concat!(
                "SELECT ", crate::firmware::leases::pending_firmware_recovery!("?1", false),
                " OR EXISTS (SELECT 1 FROM firmware_attempts a JOIN queue_site_leases l
                  ON l.owner='firmware-attempt-' || a.id OR l.owner GLOB ('firmware-attempt-' || a.id || '-*')
                  WHERE a.device_id=?1)"
            ),
        )
        .bind(device)
        .fetch_one(&mut *conn)
        .await?
        {
            return Ok(false);
        }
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

    pub(crate) async fn poll_succeeded(
        conn: &mut SqliteConnection,
        key: &str,
        device: i64,
    ) -> sqlx::Result<Option<bool>> {
        sqlx::query_scalar(
            "SELECT state = 'done' FROM queue_jobs JOIN queue_poll_jobs ON id = job_id
             WHERE operation_key = ? AND device_id = ? AND state IN ('done', 'failed')",
        )
        .bind(key)
        .bind(device)
        .fetch_optional(conn)
        .await
    }

    pub(crate) async fn forget_poll(&self, lease: &Lease) {
        self.forget_poll_deadline(&lease.site_id, lease.generation, |deadline| {
            deadline == &lease.deadline
        })
        .await;
    }

    async fn forget_poll_key(&self, site_id: &str, generation: i64, key: &str) {
        self.forget_poll_deadline(site_id, generation, |deadline| {
            deadline.poll_key.as_deref() == Some(key)
        })
        .await;
    }

    async fn forget_poll_deadline(
        &self,
        site_id: &str,
        generation: i64,
        matches: impl FnOnce(&super::LeaseDeadline) -> bool,
    ) {
        let mut deadlines = self.deadlines.lock().await;
        if let Some(site) = deadlines.get_mut(site_id) {
            if site.get(&generation).is_some_and(matches) {
                site.remove(&generation);
            }
            if site.is_empty() {
                deadlines.remove(site_id);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::poll_operation_cycle;

    #[test]
    fn poll_operation_cycle_uses_88_second_boundaries() {
        assert_eq!(poll_operation_cycle(87_999), 0);
        assert_eq!(poll_operation_cycle(88_000), 1);
        assert_eq!(poll_operation_cycle(176_000), 2);
    }
}
