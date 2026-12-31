use std::time::Duration;
use std::{
    collections::HashMap,
    future::Future,
    sync::{Arc, Mutex},
};
use tokio::time::Instant;

use sqlx::{SqliteConnection, SqlitePool};
use tokio::task::JoinSet;

macro_rules! pending_firmware_recovery {
    ($device:literal $(, $include_held:literal)?) => {
        concat!(
            "EXISTS (SELECT 1 FROM firmware_attempts recovery
                    WHERE recovery.device_id=", $device, "
                    AND ((recovery.state='failed'
                          AND recovery.outcome IN ('interrupted_by_restart','interrupted_by_cancellation'))
                       OR (", $($include_held, " AND ",)? "recovery.state='held')))"
        )
    };
}
pub(crate) use pending_firmware_recovery;

#[derive(Clone, Default)]
pub(crate) struct Cleanup(Arc<Mutex<CleanupTasks>>);

#[derive(Default)]
struct CleanupTasks {
    tasks: JoinSet<()>,
    steps: HashMap<i64, tokio::task::AbortHandle>,
}

impl CleanupTasks {
    fn spawn(
        &mut self,
        work: impl Future<Output = ()> + Send + 'static,
    ) -> tokio::task::AbortHandle {
        while let Some(result) = self.tasks.try_join_next() {
            observe(result);
        }
        self.tasks.spawn(work)
    }
}

impl Cleanup {
    pub(crate) fn spawn_step(
        &self,
        rollout: i64,
        work: impl Future<Output = ()> + Send + 'static,
    ) -> bool {
        let mut tasks = self
            .0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        tasks.steps.retain(|_, task| !task.is_finished());
        if tasks.steps.contains_key(&rollout) || tasks.steps.len() >= 16 {
            return false;
        }
        let handle = tasks.spawn(work);
        tasks.steps.insert(rollout, handle);
        true
    }

    pub(crate) async fn drain(&self) {
        loop {
            let mut tasks = {
                let mut state = self
                    .0
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                std::mem::take(&mut state.tasks)
            };
            if tasks.is_empty() {
                break;
            }
            while let Some(result) = tasks.join_next().await {
                observe(result);
            }
        }
    }
}

fn observe(result: Result<(), tokio::task::JoinError>) {
    if let Err(error) = result {
        tracing::error!(%error, "firmware.task_failed");
    }
}

pub(crate) enum Reservation {
    Reserved(SiteLease),
    PollOrBackupBusy,
    WriteOrRecoveryConflict,
}

pub(super) async fn wait_for_read_lease(reservation: Reservation, until: Instant) -> bool {
    if !matches!(reservation, Reservation::PollOrBackupBusy) || Instant::now() >= until {
        return false;
    }
    tokio::time::sleep_until((Instant::now() + Duration::from_millis(200)).min(until)).await;
    true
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
    ) -> sqlx::Result<Reservation> {
        let site: Option<String> = sqlx::query_scalar(concat!(
            "SELECT CAST(site_id AS TEXT) FROM devices d
             WHERE id=? AND site_id IS NOT NULL AND NOT ",
            pending_firmware_recovery!("d.id")
        ))
        .bind(device)
        .fetch_optional(&mut *conn)
        .await?;
        let Some(site) = site else {
            return Ok(Reservation::WriteOrRecoveryConflict);
        };
        let (reads, conflicts): (i64, i64) = sqlx::query_as(
            "SELECT count(*) FILTER (WHERE read_lease),
                    count(*) FILTER (WHERE NOT read_lease)
             FROM (
                 SELECT j.state='claimed' AND l.job_id IS NOT NULL
                        AND (p.job_id IS NOT NULL OR b.job_id IS NOT NULL) AS read_lease
                 FROM queue_jobs j
                 LEFT JOIN queue_site_leases l ON l.job_id=j.id
                 LEFT JOIN queue_poll_jobs p ON p.job_id=j.id
                 LEFT JOIN queue_backup_jobs b ON b.job_id=j.id
                 WHERE l.site_id=?1 OR (l.job_id IS NOT NULL AND (p.device_id=?2 OR b.device_id=?2))
                    OR (j.site_id=?1 AND j.state IN ('claimed','dispatching','uncertain'))
             )",
        )
        .bind(&site)
        .bind(device)
        .fetch_one(&mut *conn)
        .await?;
        if conflicts != 0 {
            return Ok(Reservation::WriteOrRecoveryConflict);
        }
        if reads != 0 {
            return Ok(Reservation::PollOrBackupBusy);
        }

        // SQLite can reuse an attempt ID if cancellation races a rolled-back commit.
        let token: String = sqlx::query_scalar("SELECT hex(randomblob(16))")
            .fetch_one(&mut *conn)
            .await?;
        let owner = format!("firmware-attempt-{attempt}-{token}");
        let job: i64 = sqlx::query_scalar(
            "INSERT INTO queue_jobs(operation_key,site_id,state,created_at,updated_at)
             VALUES (?,?,'claimed',unixepoch()*1000,unixepoch()*1000) RETURNING id",
        )
        .bind(&owner)
        .bind(&site)
        .fetch_one(&mut *conn)
        .await?;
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
        Ok(Reservation::Reserved(Self {
            pool: pool.clone(),
            cleanup: cleanup.clone(),
            owner: Some(owner),
        }))
    }

    pub(crate) async fn release(mut self, succeeded: bool) -> sqlx::Result<()> {
        if let Some(owner) = &self.owner {
            let mut tx = self.pool.begin_with("BEGIN IMMEDIATE").await?;
            release(&mut tx, owner, if succeeded { "done" } else { "failed" }).await?;
            tx.commit().await?;
            self.owner = None;
        }
        Ok(())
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

pub(super) async fn clear_cancelled_holds(conn: &mut SqliteConnection) -> sqlx::Result<()> {
    let cleared: Vec<i64> = sqlx::query_scalar(
        "UPDATE firmware_attempts AS a
         SET state='failed', outcome='held_cancelled', updated_at=strftime('%Y-%m-%dT%H:%M:%fZ','now')
         WHERE a.state='held' AND EXISTS (
             SELECT 1 FROM firmware_rollout_devices d
             JOIN firmware_rollouts r ON r.id=d.rollout_id
             WHERE r.status='cancelled' AND d.device_id=a.device_id AND (
                 d.attempt_id=a.id OR (
                     d.attempt_id IS NULL
                     AND NOT EXISTS (SELECT 1 FROM firmware_rollout_devices WHERE attempt_id=a.id)
                     AND EXISTS (SELECT 1 FROM armed_grant_dispatch_bindings b
                         WHERE b.grant_id=a.grant_id AND b.job_kind='firmware_rollout' AND b.job_id=r.id)
                 )
             )
         ) RETURNING id",
    )
    .fetch_all(&mut *conn)
    .await?;
    for id in cleared {
        let owners: Vec<String> = sqlx::query_scalar(
            "SELECT owner FROM queue_site_leases WHERE owner=?1 OR owner GLOB (?1 || '-*')",
        )
        .bind(format!("firmware-attempt-{id}"))
        .fetch_all(&mut *conn)
        .await?;
        for owner in owners {
            release(conn, &owner, "failed").await?;
        }
    }
    Ok(())
}

pub(crate) async fn reconcile(pool: &SqlitePool) -> sqlx::Result<()> {
    recover(pool, None).await
}

// Startup owns all claims. Lease-drop cleanup must never settle a live sibling.
async fn reconcile_members(conn: &mut SqliteConnection) -> sqlx::Result<()> {
    let claims: Vec<(i64, i64, Option<i64>, Option<String>)> = sqlx::query_as(
        "SELECT d.rollout_id, d.device_id, d.attempt_id,
                CASE WHEN a.id IS NULL THEN 'missing_attempt'
                     WHEN a.device_id!=d.device_id THEN 'unverified_attempt'
                     WHEN a.state='failed' THEN coalesce(nullif(trim(a.outcome),''),'failed')
                     WHEN a.outcome='verified' AND a.artifact_sha256=d.artifact_sha256
                          AND a.target_version=d.target_version AND a.model=d.model THEN NULL
                     ELSE 'unverified_attempt' END
         FROM firmware_rollout_devices d
         LEFT JOIN firmware_attempts a ON a.id=d.attempt_id
         WHERE d.status='in_flight' AND (a.id IS NULL OR a.state IN ('failed','succeeded'))
         ORDER BY d.rollout_id, d.position",
    )
    .fetch_all(&mut *conn)
    .await?;
    for (rollout, device, attempt, reason) in claims {
        let status = if reason.is_some() {
            "failed"
        } else {
            "succeeded"
        };
        sqlx::query(
            "UPDATE firmware_rollout_devices SET status=?
             WHERE rollout_id=? AND device_id=? AND status='in_flight'",
        )
        .bind(status)
        .bind(rollout)
        .bind(device)
        .execute(&mut *conn)
        .await?;
        if let Some(reason) = &reason {
            sqlx::query(
                "UPDATE firmware_rollouts SET status='held', held_device_id=?, held_reason=?,
                 updated_at=strftime('%Y-%m-%dT%H:%M:%fZ','now')
                 WHERE id=? AND status IN ('queued','running')",
            )
            .bind(device)
            .bind(reason)
            .bind(rollout)
            .execute(&mut *conn)
            .await?;
        } else {
            sqlx::query(
                "UPDATE firmware_rollouts SET status='complete',
                 updated_at=strftime('%Y-%m-%dT%H:%M:%fZ','now')
                 WHERE id=?1 AND status IN ('queued','running') AND NOT EXISTS (
                     SELECT 1 FROM firmware_rollout_devices WHERE rollout_id=?1 AND status!='succeeded')",
            )
            .bind(rollout)
            .execute(&mut *conn)
            .await?;
        }
        sqlx::query(
            "INSERT INTO audit_events(actor,request_id,action,target,detail_json)
             VALUES ('system','firmware-rollout-' || ?1,'firmware.rollout.step',?1,
                json_object('device_id',?2,'attempt_id',?3,'status',?4,'reason',?5,'restart',1))",
        )
        .bind(rollout)
        .bind(device)
        .bind(attempt)
        .bind(status)
        .bind(reason)
        .execute(&mut *conn)
        .await?;
    }
    Ok(())
}

async fn recover(pool: &SqlitePool, owner: Option<&str>) -> sqlx::Result<()> {
    let mut tx = pool.begin_with("BEGIN IMMEDIATE").await?;
    clear_cancelled_holds(&mut tx).await?;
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
        reconcile_members(&mut tx).await?;
    }
    let reason = if owner.is_some() {
        "interrupted_by_cancellation"
    } else {
        "interrupted_by_restart"
    };
    let attempts: Vec<(i64, String)> = sqlx::query_as(
        "SELECT id,state FROM firmware_attempts a
         WHERE (?1 IS NULL AND state IN ('staging','staged','activating','rebooting','reconnecting','verifying'))
            OR (?1 IS NULL AND state='held' AND EXISTS (
                SELECT 1 FROM firmware_rollout_devices d
                WHERE d.attempt_id=a.id AND d.status='in_flight'))
            OR (state IN ('held','eligible','staging','staged','activating','rebooting','reconnecting','verifying')
                AND EXISTS (SELECT 1 FROM queue_site_leases l
                    WHERE (l.owner='firmware-attempt-' || a.id OR l.owner GLOB ('firmware-attempt-' || a.id || '-*'))
                      AND (?1 IS NULL OR l.owner=?1)))"
    ).bind(owner).fetch_all(&mut *tx).await?;
    for (id, phase) in attempts {
        let needs_readback = phase != "eligible";
        if needs_readback && phase != "held" {
            sqlx::query(
                "UPDATE queue_jobs SET state='uncertain',updated_at=unixepoch()*1000
                 WHERE id IN (SELECT job_id FROM queue_site_leases
                    WHERE owner=?1 OR owner GLOB (?1 || '-*'))",
            )
            .bind(format!("firmware-attempt-{id}"))
            .execute(&mut *tx)
            .await?;
        }
        sqlx::query("UPDATE firmware_attempts SET state='failed',
                    outcome=CASE WHEN state='eligible' THEN 'interrupted_before_dispatch' ELSE ? END,
                    updated_at=strftime('%Y-%m-%dT%H:%M:%fZ','now') WHERE id=? AND state!='held'")
            .bind(reason).bind(id).execute(&mut *tx).await?;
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

pub(super) async fn blocks_firmware_preflight(
    database: &sqlx::SqlitePool,
    device_id: i64,
) -> sqlx::Result<bool> {
    sqlx::query_scalar::<_, bool>(
        concat!(
            "SELECT ", pending_firmware_recovery!("?1"),
            " OR EXISTS(SELECT 1 FROM devices d JOIN queue_site_leases l
           ON l.site_id=CAST(d.site_id AS TEXT) OR EXISTS (
             SELECT 1 FROM firmware_attempts a WHERE a.device_id=d.id
               AND (l.owner='firmware-attempt-' || a.id OR l.owner GLOB ('firmware-attempt-' || a.id || '-*')))
         WHERE d.id=?1 AND l.owner GLOB 'firmware-attempt-*')"
        )
    ).bind(device_id).fetch_one(database).await
}

#[derive(sqlx::FromRow)]
pub(crate) struct Recovery {
    pub(crate) device_id: i64,
    pub(crate) starting_version: String,
    pub(super) target_version: String,
    pub(super) model: String,
    pub(super) artifact_sha256: String,
    attempt_id: i64,
    owner: Option<String>,
    generation: Option<i64>,
}

impl Recovery {
    pub(crate) async fn pending(pool: &SqlitePool, id: i64) -> sqlx::Result<Option<Self>> {
        sqlx::query_as(
            "SELECT a.id AS attempt_id,a.device_id,a.starting_version,a.target_version,a.model,a.artifact_sha256,
                    l.owner,l.generation
             FROM firmware_attempts a LEFT JOIN queue_site_leases l
               ON (l.owner='firmware-attempt-' || a.id OR l.owner GLOB ('firmware-attempt-' || a.id || '-*'))
             WHERE a.id=? AND ((a.state='failed'
               AND a.outcome IN ('interrupted_by_restart','interrupted_by_cancellation'))
               OR a.state='held')
               AND (l.owner IS NULL OR EXISTS (
                   SELECT 1 FROM queue_jobs j WHERE j.id=l.job_id AND j.state='uncertain'))",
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
            "SELECT EXISTS(SELECT 1 FROM firmware_attempts WHERE id=?1
                 AND ((state='failed' AND outcome IN ('interrupted_by_restart','interrupted_by_cancellation'))
                      OR state='held'))
             AND (?2 IS NULL OR EXISTS(SELECT 1 FROM queue_site_leases l JOIN queue_jobs j ON j.id=l.job_id
              WHERE l.owner=?2 AND l.generation=?3 AND j.state='uncertain'))",
        )
        .bind(self.attempt_id)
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
        sqlx::query(
            "UPDATE firmware_attempts SET state='failed',outcome='recovery_verified' WHERE id=?",
        )
        .bind(self.attempt_id)
        .execute(&mut *tx)
        .await?;
        tx.commit().await?;
        Ok(true)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    async fn fixture() -> sqlx::Result<SqlitePool> {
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
        Ok(db)
    }

    #[tokio::test]
    async fn held_attempt_releases_site_and_requires_readback_for_writes() -> sqlx::Result<()> {
        let db = fixture().await?;
        sqlx::query(
            "INSERT INTO firmware_artifacts(sha256,filename,size) VALUES (?, 'test.bin', 1)",
        )
        .bind("a".repeat(64))
        .execute(&db)
        .await?;
        sqlx::query("INSERT INTO firmware_attempts(id,device_id,artifact_sha256,model,starting_version,target_version,state)
                     VALUES (10,1,?,'TNA-301','1','2','activating')")
            .bind("a".repeat(64)).execute(&db).await?;
        let cleanup = Cleanup::default();
        let mut tx = db.begin().await?;
        let Reservation::Reserved(lease) =
            SiteLease::reserve(&mut tx, &db, &cleanup, 1, 10).await?
        else {
            return Err(sqlx::Error::RowNotFound);
        };
        tx.commit().await?;
        sqlx::query("UPDATE firmware_attempts SET state='held' WHERE id=10")
            .execute(&db)
            .await?;
        lease.release(false).await?;
        assert!(Recovery::pending(&db, 10).await?.is_some());

        let retained: bool = sqlx::query_scalar(
            "SELECT EXISTS(SELECT 1 FROM queue_site_leases WHERE site_id='1' AND job_id IS NOT NULL)",
        )
        .fetch_one(&db)
        .await?;
        assert!(!retained, "held attempt must release its site lease");
        let mut tx = db.begin().await?;
        assert!(matches!(
            SiteLease::reserve(&mut tx, &db, &cleanup, 1, 11).await?,
            Reservation::WriteOrRecoveryConflict
        ));
        tx.rollback().await?;
        reconcile(&db).await?;
        reconcile(&db).await?;
        let recovery = Recovery::pending(&db, 10)
            .await?
            .ok_or(sqlx::Error::RowNotFound)?;
        assert!(
            recovery
                .confirm(&db, &crate::auth::Admin::for_test(), "TNA-301", "2", "2")
                .await?
        );
        let mut tx = db.begin_with("BEGIN IMMEDIATE").await?;
        let Reservation::Reserved(lease) =
            SiteLease::reserve(&mut tx, &db, &cleanup, 1, 11).await?
        else {
            return Err(sqlx::Error::RowNotFound);
        };
        tx.commit().await?;
        lease.release(true).await?;
        cleanup.drain().await;
        Ok(())
    }
    #[tokio::test]
    async fn only_background_read_leases_retry_in_a_new_transaction() -> sqlx::Result<()> {
        let db = fixture().await?;
        let cleanup = Cleanup::default();
        sqlx::raw_sql(
            "INSERT INTO queue_jobs VALUES (1,'poll','1','claimed',0,0);
             INSERT INTO queue_site_leases VALUES ('1',1,'poll',999,1);
             INSERT INTO queue_poll_jobs VALUES (1,1);",
        )
        .execute(&db)
        .await?;
        let mut tx = db.begin_with("BEGIN IMMEDIATE").await?;
        let miss = SiteLease::reserve(&mut tx, &db, &cleanup, 1, 10).await?;
        assert!(matches!(miss, Reservation::PollOrBackupBusy));
        tx.rollback().await?;
        let until = Instant::now() + Duration::from_secs(12);
        let (retry, released) = tokio::join!(wait_for_read_lease(miss, until), async {
            let mut tx = db.begin_with("BEGIN IMMEDIATE").await?;
            release(&mut tx, "poll", "done").await?;
            tx.commit().await
        });
        assert!(retry);
        released?;
        let mut tx = db.begin_with("BEGIN IMMEDIATE").await?;
        let Reservation::Reserved(lease) =
            SiteLease::reserve(&mut tx, &db, &cleanup, 1, 10).await?
        else {
            return Err(sqlx::Error::RowNotFound);
        };
        let conflict = SiteLease::reserve(&mut tx, &db, &cleanup, 1, 11).await?;
        assert!(matches!(conflict, Reservation::WriteOrRecoveryConflict));
        tx.commit().await?;
        assert!(!wait_for_read_lease(conflict, until).await);
        lease.release(true).await?;
        Ok(())
    }

    #[tokio::test]
    async fn supervised_step_finishes_after_response_receiver_is_dropped() {
        let cleanup = Cleanup::default();
        let (admit, response) = tokio::sync::oneshot::channel::<()>();
        let (proceed, admitted) = tokio::sync::oneshot::channel();
        let (finish, finished) = tokio::sync::oneshot::channel();
        assert!(cleanup.spawn_step(1, async move {
            assert!(admitted.await.is_ok());
            assert!(admit.send(()).is_err());
            let _ = finish.send(());
        }));
        drop(response);
        assert!(proceed.send(()).is_ok());
        cleanup.drain().await;
        assert!(finished.await.is_ok());
    }
}
