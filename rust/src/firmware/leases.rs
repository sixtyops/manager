use std::sync::{Arc, Mutex};

use sqlx::{SqliteConnection, SqlitePool};
use tokio::task::JoinSet;

macro_rules! pending_firmware_recovery {
    ($device:literal) => {
        concat!(
            "EXISTS (SELECT 1 FROM firmware_attempts recovery
                    WHERE recovery.device_id=", $device, "
                    AND recovery.state='failed'
                    AND recovery.outcome IN ('interrupted_by_restart','interrupted_by_cancellation'))"
        )
    };
}
pub(crate) use pending_firmware_recovery;

#[derive(Clone, Default)]
pub(crate) struct Cleanup(Arc<Mutex<JoinSet<()>>>);

impl Cleanup {
    pub(crate) async fn drain(&self) {
        let mut tasks = std::mem::take(
            &mut *self
                .0
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner),
        );
        while let Some(result) = tasks.join_next().await {
            observe(result);
        }
    }
}

fn observe(result: Result<(), tokio::task::JoinError>) {
    if let Err(error) = result {
        tracing::error!(%error, "firmware.lease_cleanup_failed");
    }
}

pub(crate) struct SiteLease {
    pool: SqlitePool,
    cleanup: Cleanup,
    owner: Option<String>,
}

impl SiteLease {
    pub(crate) async fn reserve(
        conn: &mut SqliteConnection,
        pool: &SqlitePool,
        cleanup: &Cleanup,
        device: i64,
        attempt: i64,
    ) -> sqlx::Result<Option<Self>> {
        // SQLite can reuse an attempt ID if cancellation races a rolled-back commit.
        let token: String = sqlx::query_scalar("SELECT hex(randomblob(16))")
            .fetch_one(&mut *conn)
            .await?;
        let owner = format!("firmware-attempt-{attempt}-{token}");
        let job: Option<(i64, String)> = sqlx::query_as(
            concat!("INSERT INTO queue_jobs(operation_key,site_id,state,created_at,updated_at)
             SELECT ?, CAST(d.site_id AS TEXT), 'claimed', unixepoch()*1000, unixepoch()*1000
             FROM devices d WHERE d.id=? AND d.site_id IS NOT NULL
               AND NOT ", pending_firmware_recovery!("d.id"), "
               AND NOT EXISTS (SELECT 1 FROM queue_site_leases WHERE site_id=CAST(d.site_id AS TEXT) AND job_id IS NOT NULL)
               AND NOT EXISTS (SELECT 1 FROM queue_site_leases l
                   LEFT JOIN queue_poll_jobs p ON p.job_id=l.job_id
                   LEFT JOIN queue_backup_jobs b ON b.job_id=l.job_id
                   WHERE p.device_id=d.id OR b.device_id=d.id)
               AND NOT EXISTS (SELECT 1 FROM queue_jobs WHERE site_id=CAST(d.site_id AS TEXT) AND state IN ('claimed','dispatching','uncertain'))
             RETURNING id,site_id"),
        ).bind(&owner).bind(device).fetch_optional(&mut *conn).await?;
        let Some((job, site)) = job else {
            return Ok(None);
        };
        // Only completion or restart recovery can release a flash in progress.
        sqlx::query(
            "INSERT INTO queue_site_leases(site_id,job_id,owner,expires_at,generation)
             VALUES (?,?,?,?,1) ON CONFLICT(site_id) DO UPDATE SET
             job_id=excluded.job_id, owner=excluded.owner, expires_at=excluded.expires_at,
             generation=generation+1",
        )
        .bind(site)
        .bind(job)
        .bind(&owner)
        .bind(i64::MAX)
        .execute(conn)
        .await?;
        Ok(Some(Self {
            pool: pool.clone(),
            cleanup: cleanup.clone(),
            owner: Some(owner),
        }))
    }

    pub(crate) async fn release(mut self) -> sqlx::Result<()> {
        if let Some(owner) = &self.owner {
            let mut tx = self.pool.begin_with("BEGIN IMMEDIATE").await?;
            release(&mut tx, owner, "done").await?;
            tx.commit().await?;
            self.owner = None;
        }
        Ok(())
    }

    pub(crate) fn retain(mut self) {
        self.owner = None;
    }
}

impl Drop for SiteLease {
    fn drop(&mut self) {
        let Some(owner) = self.owner.take() else {
            return;
        };
        let pool = self.pool.clone();
        let mut tasks = self
            .cleanup
            .0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        while let Some(result) = tasks.try_join_next() {
            observe(result);
        }
        tasks.spawn(async move {
            if let Err(error) = recover(&pool, Some(&owner)).await {
                tracing::error!(%error, %owner, "firmware.lease_release_failed");
            }
        });
    }
}

async fn release(conn: &mut SqliteConnection, owner: &str, state: &str) -> sqlx::Result<()> {
    sqlx::query(
        "UPDATE queue_jobs SET state=?, updated_at=unixepoch()*1000
                 WHERE id IN (SELECT job_id FROM queue_site_leases WHERE owner=?)",
    )
    .bind(state)
    .bind(owner)
    .execute(&mut *conn)
    .await?;
    sqlx::query(
        "UPDATE queue_site_leases SET job_id=NULL,owner=NULL,expires_at=NULL WHERE owner=?",
    )
    .bind(owner)
    .execute(conn)
    .await?;
    Ok(())
}

pub(crate) async fn reconcile(pool: &SqlitePool) -> sqlx::Result<()> {
    recover(pool, None).await
}

async fn recover(pool: &SqlitePool, owner: Option<&str>) -> sqlx::Result<()> {
    let mut tx = pool.begin_with("BEGIN IMMEDIATE").await?;
    if owner.is_none() {
        // Earlier builds recorded confirmed readback and pre-dispatch recovery in the audit log.
        sqlx::query(
            "UPDATE firmware_attempts AS a
             SET outcome=CASE WHEN evidence.verified THEN 'recovery_verified'
                              ELSE 'interrupted_before_dispatch' END
             FROM (
                 SELECT target, max(action='firmware.attempt.recovery_verified') AS verified
                 FROM audit_events
                 WHERE action='firmware.attempt.recovery_verified'
                    OR (actor='system' AND request_id='firmware-attempt-' || target
                        AND action IN ('firmware.attempt.interrupted_by_restart',
                                       'firmware.attempt.interrupted_by_cancellation')
                        AND CASE WHEN json_valid(detail_json) THEN
                            json_extract(detail_json, '$.phase')='eligible'
                            AND json_extract(detail_json, '$.readback_required')=0 END)
                 GROUP BY target
             ) AS evidence
             WHERE evidence.target=CAST(a.id AS TEXT) AND a.state='failed'
               AND a.outcome IN ('interrupted_by_restart','interrupted_by_cancellation')",
        )
        .execute(&mut *tx)
        .await?;
    }
    let reason = if owner.is_some() {
        "interrupted_by_cancellation"
    } else {
        "interrupted_by_restart"
    };
    let attempts: Vec<(i64, String)> = sqlx::query_as(
        "SELECT id,state FROM firmware_attempts a
         WHERE (?1 IS NULL AND state IN ('staging','staged','activating','rebooting','reconnecting','verifying'))
            OR (state IN ('eligible','staging','staged','activating','rebooting','reconnecting','verifying')
                AND EXISTS (SELECT 1 FROM queue_site_leases l
                    WHERE (l.owner='firmware-attempt-' || a.id OR l.owner GLOB ('firmware-attempt-' || a.id || '-*'))
                      AND (?1 IS NULL OR l.owner=?1)))"
    ).bind(owner).fetch_all(&mut *tx).await?;
    for (id, phase) in attempts {
        let needs_readback = phase != "eligible";
        if needs_readback {
            sqlx::query(
                "UPDATE queue_jobs SET state='uncertain',updated_at=unixepoch()*1000
                 WHERE id IN (SELECT job_id FROM queue_site_leases
                    WHERE owner=?1 OR owner GLOB (?1 || '-*'))",
            )
            .bind(format!("firmware-attempt-{id}"))
            .execute(&mut *tx)
            .await?;
        }
        let outcome = if needs_readback {
            reason
        } else {
            "interrupted_before_dispatch"
        };
        sqlx::query("UPDATE firmware_attempts SET state='failed',outcome=?,updated_at=strftime('%Y-%m-%dT%H:%M:%fZ','now') WHERE id=?")
            .bind(outcome).bind(id).execute(&mut *tx).await?;
        sqlx::query("UPDATE firmware_rollout_devices SET status='held' WHERE attempt_id=?")
            .bind(id)
            .execute(&mut *tx)
            .await?;
        sqlx::query(
            "UPDATE firmware_rollouts SET status='held',held_reason=?1,
                     held_device_id=(SELECT device_id FROM firmware_attempts WHERE id=?2),
                     updated_at=strftime('%Y-%m-%dT%H:%M:%fZ','now')
                     WHERE status IN ('queued','running') AND id IN
                     (SELECT rollout_id FROM firmware_rollout_devices WHERE attempt_id=?2)",
        )
        .bind(reason)
        .bind(id)
        .execute(&mut *tx)
        .await?;
        sqlx::query(
            "INSERT INTO audit_events(actor,request_id,action,target,detail_json)
                     VALUES ('system','firmware-attempt-' || ?1,'firmware.attempt.' || ?2,?1,
                     json_object('outcome',?2,'readback_required',?3,'phase',?4))",
        )
        .bind(id)
        .bind(reason)
        .bind(needs_readback)
        .bind(phase)
        .execute(&mut *tx)
        .await?;
    }
    let owners: Vec<String> = sqlx::query_scalar(
        "SELECT l.owner FROM queue_site_leases l
         WHERE l.owner GLOB 'firmware-attempt-*' AND (?1 IS NULL OR l.owner=?1)
           AND NOT EXISTS (SELECT 1 FROM queue_jobs j JOIN firmware_attempts a
             ON l.owner='firmware-attempt-' || a.id OR l.owner GLOB ('firmware-attempt-' || a.id || '-*')
             WHERE j.id=l.job_id AND j.state='uncertain' AND a.state='failed'
               AND a.outcome IN ('interrupted_by_restart','interrupted_by_cancellation'))"
    ).bind(owner).fetch_all(&mut *tx).await?;
    for token in owners {
        release(&mut tx, &token, "failed").await?;
    }
    tx.commit().await
}

#[derive(sqlx::FromRow)]
pub(crate) struct Recovery {
    pub(crate) device_id: i64,
    pub(crate) starting_version: String,
    target_version: String,
    model: String,
    attempt_id: i64,
    owner: Option<String>,
    generation: Option<i64>,
}

impl Recovery {
    pub(crate) async fn pending(pool: &SqlitePool, id: i64) -> sqlx::Result<Option<Self>> {
        sqlx::query_as(
            "SELECT a.id AS attempt_id,a.device_id,a.starting_version,a.target_version,a.model,
                    l.owner,l.generation
             FROM firmware_attempts a LEFT JOIN queue_site_leases l
               ON (l.owner='firmware-attempt-' || a.id OR l.owner GLOB ('firmware-attempt-' || a.id || '-*'))
               AND EXISTS (SELECT 1 FROM queue_jobs j WHERE j.id=l.job_id AND j.state='uncertain')
             WHERE a.id=? AND a.state='failed'
               AND a.outcome IN ('interrupted_by_restart','interrupted_by_cancellation')",
        ).bind(id).fetch_optional(pool).await
    }

    pub(crate) async fn confirm(
        self,
        pool: &SqlitePool,
        admin: &crate::auth::Admin,
        model: &str,
        running: &str,
        active_bank: &str,
    ) -> sqlx::Result<bool> {
        if model != self.model
            || running.is_empty()
            || running != active_bank
            || (running != self.starting_version && running != self.target_version)
        {
            return Ok(false);
        }
        let mut tx = pool.begin_with("BEGIN IMMEDIATE").await?;
        let current: bool = sqlx::query_scalar(
            "SELECT EXISTS(SELECT 1 FROM firmware_attempts WHERE id=? AND state='failed'
                 AND outcome IN ('interrupted_by_restart','interrupted_by_cancellation'))
             AND (? OR EXISTS(SELECT 1 FROM queue_site_leases l JOIN queue_jobs j ON j.id=l.job_id
              WHERE l.owner=? AND l.generation=? AND j.state='uncertain'))",
        )
        .bind(self.attempt_id)
        .bind(self.owner.is_none())
        .bind(&self.owner)
        .bind(self.generation)
        .fetch_one(&mut *tx)
        .await?;
        if !current {
            return Ok(false);
        }
        admin
            .record(
                &mut tx,
                "firmware.attempt.recovery_verified",
                self.attempt_id,
            )
            .await?;
        if let Some(owner) = &self.owner {
            release(&mut tx, owner, "failed").await?;
        }
        sqlx::query("UPDATE firmware_attempts SET outcome='recovery_verified' WHERE id=?")
            .bind(self.attempt_id)
            .execute(&mut *tx)
            .await?;
        tx.commit().await?;
        Ok(true)
    }
}

#[cfg(test)]
mod tests {
    use super::{Cleanup, SiteLease};

    #[tokio::test]
    async fn retained_held_attempt_lease_blocks_another_attempt() -> Result<(), sqlx::Error> {
        let db = sqlx::sqlite::SqlitePoolOptions::new()
            .max_connections(1)
            .connect("sqlite::memory:")
            .await?;
        crate::bootstrap::storage::MIGRATIONS.run(&db).await?;
        sqlx::query("INSERT INTO sites(id,name) VALUES(1,'site')")
            .execute(&db)
            .await?;
        sqlx::query("INSERT INTO secret_versions VALUES ('s',1,'pending',1,'')")
            .execute(&db)
            .await?;
        sqlx::query("INSERT INTO devices(id,ip,site_id,vendor,model,role,secret_id,secret_version) VALUES(1,'192.0.2.1',1,'tachyon','TNA-301','ap','s',1)")
            .execute(&db)
            .await?;
        let cleanup = Cleanup::default();
        let mut tx = db.begin().await?;
        let lease = SiteLease::reserve(&mut tx, &db, &cleanup, 1, 10)
            .await?
            .ok_or(sqlx::Error::RowNotFound)?;
        tx.commit().await?;
        lease.retain();

        let retained: bool = sqlx::query_scalar(
            "SELECT EXISTS(SELECT 1 FROM queue_site_leases WHERE site_id='1' AND job_id IS NOT NULL)",
        )
        .fetch_one(&db)
        .await?;
        assert!(retained, "held attempt must keep its site lease");
        let mut tx = db.begin().await?;
        assert!(
            SiteLease::reserve(&mut tx, &db, &cleanup, 1, 11)
                .await?
                .is_none()
        );
        tx.rollback().await?;
        cleanup.drain().await;
        Ok(())
    }
}
