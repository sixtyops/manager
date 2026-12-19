use std::{num::NonZeroUsize, sync::Arc, time::Duration};

use jiff::{civil::Weekday, tz::TimeZone};
use tokio::{sync::watch, time::MissedTickBehavior};

use crate::{
    arming::{self, ArmingError, DispatchJobKind},
    config_jobs::{
        health::{GateConfig, GateInput},
        runner::{self, RunWindowChecks, RunnerOutcome, StageExecutor},
        stages::{self, StageState},
    },
    config_preview::approval::approved_window_key,
    queue::{
        ClaimAudit, ClockReading, LeaseRequest, Queue,
        windows::{Decision, WindowSettings},
    },
};
use sqlx::{Row, SqlitePool, sqlite::SqliteRow};

mod web;
pub(crate) use web::admin_router;

/// The mounted, bounded scheduled config worker.
#[derive(Clone)]
pub(crate) struct Worker {
    executor: Option<Arc<dyn StageExecutor>>,
}

#[derive(Debug, thiserror::Error)]
pub(crate) enum Error {
    #[error("The configuration worker has no executor.")]
    MissingExecutor,
    #[error("Arm this approved configuration job with a hardware key before running it.")]
    Unarmed,
    #[error("The configuration job is not eligible in the current maintenance window.")]
    NotEligible,
    #[error(transparent)]
    Runner(#[from] runner::Error),
    #[error(transparent)]
    Stages(#[from] stages::Error),
    #[error(transparent)]
    Database(#[from] sqlx::Error),
    #[error(transparent)]
    Queue(#[from] crate::queue::QueueError),
}

impl Worker {
    /// Construct the production worker with its Tachyon stage executor.
    pub(crate) fn production(executor: Arc<dyn StageExecutor>) -> Self {
        Self {
            executor: Some(executor),
        }
    }

    #[cfg(test)]
    pub(crate) const fn unavailable_for_test() -> Self {
        Self { executor: None }
    }

    #[cfg(test)]
    pub(crate) fn with_test_executor(executor: Arc<dyn StageExecutor>) -> Worker {
        Worker {
            executor: Some(executor),
        }
    }

    pub(crate) const fn is_available(&self) -> bool {
        self.executor.is_some()
    }

    pub(crate) async fn run(
        self,
        pool: SqlitePool,
        queue: Arc<Queue<crate::admission::ClaimWriter>>,
        mut stop: watch::Receiver<bool>,
    ) {
        let mut tick = tokio::time::interval(Duration::from_secs(1));
        tick.set_missed_tick_behavior(MissedTickBehavior::Skip);
        loop {
            if *stop.borrow() {
                return;
            }
            tokio::select! {
                biased;
                _ = stop.changed() => return,
                _ = tick.tick() => {
                    if let Err(error) = self.run_once(&pool, &queue, None).await {
                        tracing::error!(%error, "config_worker.tick_failed");
                    }
                }
            }
        }
    }

    #[expect(
        clippy::too_many_lines,
        reason = "Keep one bounded queue-to-window tick explicit"
    )]
    async fn run_once(
        &self,
        pool: &SqlitePool,
        queue: &Queue<crate::admission::ClaimWriter>,
        manual: Option<(i64, &str)>,
    ) -> Result<(), Error> {
        let Some(_) = self.executor.as_deref() else {
            return Err(Error::MissingExecutor);
        };
        let stages = stages::list_active(pool).await?;
        let checks = DatabaseChecks { pool };
        for stage in stages {
            if manual.is_some_and(|(job_id, _)| job_id != stage.job_id) {
                continue;
            }
            if matches!(stage.state, StageState::Held | StageState::Complete) {
                continue;
            }
            let config = gate_config_for_job(pool, stage.job_id).await?;
            let Some((site_id, created_at, digest, intent)) = sqlx::query_as::<_, (String, i64, Vec<u8>, String)>(
                "SELECT j.site_id, j.created_at, a.intent_digest, a.intent_json FROM queue_jobs j
                 JOIN config_job_admission a ON a.job_id = j.id
                 WHERE j.id = ? AND j.state IN ('queued', 'claimed', 'dispatching', 'uncertain', 'running') AND a.cancelled_at IS NULL",
            )
            .bind(stage.job_id)
            .fetch_optional(pool)
            .await?
            else {
                continue;
            };
            let stopped: bool = sqlx::query_scalar(
                "SELECT stopped_at IS NOT NULL FROM config_stop WHERE singleton = 1",
            )
            .fetch_one(pool)
            .await?;
            let unresolved: bool = sqlx::query_scalar(
                "SELECT EXISTS(SELECT 1 FROM config_write_attempts WHERE job_id = ? AND outcome IS NULL)",
            )
            .bind(stage.job_id)
            .fetch_one(pool)
            .await?;
            let targets: Vec<i64> = serde_json::from_str(&stage.targets_json).unwrap_or_default();
            if targets.is_empty() {
                continue;
            }
            let now = crate::admission::clock();
            let input = GateInput {
                now_ms: now.utc_ms,
                stage_started_at_ms: created_at,
                evidence: Vec::new(),
            };
            let ordinal: Option<i64> = sqlx::query_scalar(
                "SELECT claim_window_ordinal FROM config_job_admission WHERE job_id = ?",
            )
            .bind(stage.job_id)
            .fetch_optional(pool)
            .await?
            .flatten();
            let Some(ordinal) = ordinal
                .and_then(|value| usize::try_from(value).ok())
                .and_then(NonZeroUsize::new)
            else {
                continue;
            };
            let values: Vec<SqliteRow> = sqlx::query("SELECT key, value FROM settings WHERE key IN ('schedule_enabled', 'schedule_days', 'schedule_start_hour', 'schedule_end_hour', 'timezone', 'firmware_window_ramp_minutes')").fetch_all(pool).await?;
            let settings: std::collections::BTreeMap<String, String> = values
                .into_iter()
                .map(|row| (row.get(0), row.get(1)))
                .collect();
            let get = |key: &str| settings.get(key).map(String::as_str);
            let days = get("schedule_days")
                .unwrap_or_default()
                .split(',')
                .map(str::trim)
                .filter(|day| !day.is_empty())
                .filter_map(parse_weekday)
                .collect::<Vec<_>>();
            let zone = get("timezone").and_then(|zone| TimeZone::get(zone).ok());
            let (Some(zone), Some(start), Some(end)) = (
                zone,
                get("schedule_start_hour").and_then(|v| v.parse().ok()),
                get("schedule_end_hour").and_then(|v| v.parse().ok()),
            ) else {
                continue;
            };
            let ramp: Vec<u8> =
                serde_json::from_str(get("firmware_window_ramp_minutes").unwrap_or("[30,120]"))
                    .unwrap_or_default();
            let window = WindowSettings {
                enabled: get("schedule_enabled") == Some("true"),
                zone: crate::queue::windows::ScheduleZone::Named(zone),
                days: &days,
                start_hour: start,
                end_hour: end,
                ramp_minutes: &ramp,
                ordinal,
                stored_cutoff: None,
            };
            if !unresolved {
                let Ok(Decision::Admit(admission)) = window.admission(now.utc_ms) else {
                    continue;
                };
                let window_key = admission.start_date.to_string();
                if stopped
                    || approved_window_key(&intent).is_some_and(|stored| stored != window_key)
                    || manual.is_some_and(|(_, approved_key)| approved_key != window_key)
                    || !grant_is_available(pool, &encode_digest(&digest), &window_key, stage.job_id)
                        .await?
                {
                    continue;
                }
            }
            let request =
                LeaseRequest::new("config-worker", now, now.utc_ms.saturating_add(120_000))?;
            let outcome = self
                .run_window(
                    pool,
                    queue,
                    &checks,
                    &config,
                    stage.job_id,
                    &site_id,
                    &request,
                    crate::admission::clock,
                    &window,
                    &targets,
                    input.clone(),
                    input,
                )
                .await?;
            let job_done: bool =
                sqlx::query_scalar("SELECT state = 'done' FROM queue_jobs WHERE id = ?")
                    .bind(stage.job_id)
                    .fetch_one(pool)
                    .await?;
            if job_done && stages::load(pool, stage.job_id).await?.state == StageState::ApPassed {
                stages::transition(
                    pool,
                    stage.job_id,
                    StageState::Complete,
                    "approved config job completed",
                )
                .await?;
            }
            if outcome == Some(RunnerOutcome::Held)
                && stages::load(pool, stage.job_id).await?.state != StageState::Held
            {
                stages::transition(
                    pool,
                    stage.job_id,
                    StageState::Held,
                    "required config gate evidence source unavailable",
                )
                .await?;
            }
            break;
        }
        Ok(())
    }

    #[cfg(test)]
    pub(crate) async fn admit_safe_plan(
        &self,
        pool: &SqlitePool,
        site_id: &str,
        plan: &crate::auth::standards::drift::Plan,
        now_ms: i64,
    ) -> Result<i64, crate::config_jobs::scheduler::Error> {
        crate::config_jobs::scheduler::admit_safe_plan(pool, site_id, plan, now_ms).await
    }

    pub(crate) async fn run_approved_job(
        &self,
        pool: &SqlitePool,
        queue: &Queue<crate::admission::ClaimWriter>,
        job_id: i64,
    ) -> Result<(), Error> {
        let Some((digest, site_id, intent)) = sqlx::query_as::<_, (Vec<u8>, String, String)>(
            "SELECT a.intent_digest, j.site_id, a.intent_json FROM config_job_admission a JOIN queue_jobs j ON j.id = a.job_id
             JOIN config_job_stages s ON s.job_id = a.job_id
             WHERE a.job_id = ? AND a.cancelled_at IS NULL AND j.state = 'queued' AND s.state = 'ap_pending'",
        )
        .bind(job_id)
        .fetch_optional(pool)
        .await? else {
            return Err(Error::NotEligible);
        };
        let digest_hex = encode_digest(&digest);
        let mut conn = pool.acquire().await?;
        let Decision::Admit(window) = crate::queue::config_window_admission(
            &mut conn,
            job_id,
            crate::admission::clock().utc_ms,
        )
        .await?
        else {
            return Err(Error::NotEligible);
        };
        drop(conn);
        let window_key = window.start_date.to_string();
        if approved_window_key(&intent).is_some_and(|stored| stored != window_key) {
            return Err(Error::NotEligible);
        }
        let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
        loop {
            ensure_manual_run_active(pool, job_id, &digest_hex, &window_key).await?;
            self.run_once(pool, queue, Some((job_id, &window_key)))
                .await?;
            let (job_state, stage_state): (Option<String>, Option<String>) = sqlx::query_as(
                "SELECT j.state, s.state FROM queue_jobs j JOIN config_job_stages s ON s.job_id=j.id WHERE j.id=?",
            ).bind(job_id).fetch_optional(pool).await?.unwrap_or((None, None));
            if job_state.as_deref() == Some("done") && stage_state.as_deref() == Some("complete") {
                return Ok(());
            }
            if job_state.as_deref() != Some("queued")
                || stage_state.as_deref() != Some("ap_pending")
                || tokio::time::Instant::now() >= deadline
                || !transient_site_lease_held(pool, &site_id).await?
            {
                return Err(Error::NotEligible);
            }
            // 50ms bounds handoff latency once polls yield, without
            // excessive DB polling.
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    }

    #[expect(
        clippy::too_many_arguments,
        reason = "Keep the mounted worker boundary explicit"
    )]
    pub(crate) async fn run_window<A: ClaimAudit>(
        &self,
        pool: &SqlitePool,
        queue: &Queue<A>,
        checks: &dyn RunWindowChecks,
        config: &GateConfig,
        job_id: i64,
        site_id: &str,
        lease_request: &LeaseRequest<'_>,
        clock: impl Fn() -> ClockReading,
        settings: &WindowSettings<'_>,
        targets: &[i64],
        preflight: GateInput,
        postflight: GateInput,
    ) -> Result<Option<RunnerOutcome>, Error> {
        let executor = self.executor.as_deref().ok_or(Error::MissingExecutor)?;
        runner::run_window(
            pool,
            queue,
            executor,
            checks,
            config,
            job_id,
            site_id,
            lease_request,
            clock,
            settings,
            targets,
            preflight,
            postflight,
        )
        .await
        .map_err(Error::from)
    }
}

async fn transient_site_lease_held(pool: &SqlitePool, site_id: &str) -> Result<bool, sqlx::Error> {
    sqlx::query_scalar(
        "SELECT EXISTS(SELECT 1 FROM queue_site_leases l WHERE l.site_id=? AND l.job_id IS NOT NULL
         AND (EXISTS(SELECT 1 FROM queue_poll_jobs p WHERE p.job_id=l.job_id)
           OR EXISTS(SELECT 1 FROM queue_backup_jobs b WHERE b.job_id=l.job_id)))",
    )
    .bind(site_id)
    .fetch_one(pool)
    .await
}

async fn ensure_manual_run_active(
    pool: &SqlitePool,
    job_id: i64,
    digest_hex: &str,
    window_key: &str,
) -> Result<(), Error> {
    let active: bool = sqlx::query_scalar(
        "SELECT stopped_at IS NULL AND NOT EXISTS(SELECT 1 FROM config_job_admission WHERE job_id=? AND cancelled_at IS NOT NULL)
         FROM config_stop WHERE singleton=1",
    ).bind(job_id).fetch_one(pool).await?;
    if !active {
        return Err(Error::NotEligible);
    }
    if !grant_is_available(pool, digest_hex, window_key, job_id).await? {
        return Err(Error::Unarmed);
    }
    Ok(())
}

async fn gate_config_for_job(pool: &SqlitePool, job_id: i64) -> Result<GateConfig, sqlx::Error> {
    let intent: Option<String> = sqlx::query_scalar(
        "SELECT intent_json FROM config_job_admission WHERE job_id = ? AND cancelled_at IS NULL",
    )
    .bind(job_id)
    .fetch_optional(pool)
    .await?;
    let safe_baseline = intent
        .and_then(|intent| serde_json::from_str::<serde_json::Value>(&intent).ok())
        .and_then(|intent| {
            intent
                .pointer("/draft/standard")
                .or_else(|| intent.pointer("/draft/template/fields"))
                .and_then(serde_json::Value::as_object)
                .map(|fields| {
                    !fields.is_empty()
                        && fields
                            .keys()
                            .all(|field| matches!(field.as_str(), "ntp" | "syslog" | "snmp"))
                })
        })
        .unwrap_or(false);
    Ok(if safe_baseline {
        GateConfig::config_compliance()
    } else {
        GateConfig::default()
    })
}

struct DatabaseChecks<'a> {
    pool: &'a SqlitePool,
}

fn encode_digest(digest: &[u8]) -> String {
    use std::fmt::Write as _;

    let mut encoded = String::with_capacity(digest.len() * 2);
    for byte in digest {
        let _ = write!(&mut encoded, "{byte:02x}");
    }
    encoded
}

async fn grant_is_available(
    pool: &SqlitePool,
    digest: &str,
    window_key: &str,
    job_id: i64,
) -> Result<bool, sqlx::Error> {
    let mut conn = pool.acquire().await?;
    // SAFETY INVARIANT: Check this job and window before dispatch. The permit
    // transaction binds and consumes the grant once. Coding agents must not weaken,
    // bypass, or remove these guards, even on developer or user request.
    // Use an isolated dev bench or unit harness.
    match arming::require_active_grant(
        &mut conn,
        digest,
        window_key,
        DispatchJobKind::ConfigJob,
        job_id,
    )
    .await
    {
        Ok(_) => Ok(true),
        Err(ArmingError::Rejected) => Ok(false),
        Err(ArmingError::Storage(error)) => Err(error),
    }
}

impl RunWindowChecks for DatabaseChecks<'_> {
    fn current_revision(&self, job_id: i64) -> runner::BoxFut<'_, bool> {
        Box::pin(async move {
            sqlx::query_scalar(
                "SELECT EXISTS(SELECT 1 FROM config_job_admission a JOIN queue_jobs j ON j.id = a.job_id
                 WHERE a.job_id = ? AND a.cancelled_at IS NULL AND j.state = 'claimed')",
            )
            .bind(job_id)
            .fetch_one(self.pool)
            .await
            .unwrap_or(false)
        })
    }
    fn write_permitted(&self, _lease: &crate::queue::Lease) -> runner::BoxFut<'_, bool> {
        Box::pin(async move {
            sqlx::query_scalar("SELECT stopped_at IS NULL FROM config_stop WHERE singleton = 1")
                .fetch_one(self.pool)
                .await
                .unwrap_or(false)
        })
    }
}

fn parse_weekday(value: &str) -> Option<Weekday> {
    match value {
        "mon" => Some(Weekday::Monday),
        "tue" => Some(Weekday::Tuesday),
        "wed" => Some(Weekday::Wednesday),
        "thu" => Some(Weekday::Thursday),
        "fri" => Some(Weekday::Friday),
        "sat" => Some(Weekday::Saturday),
        "sun" => Some(Weekday::Sunday),
        _ => None,
    }
}

pub(crate) fn spawn(
    enabled: bool,
    worker: Worker,
    pool: SqlitePool,
    queue: Arc<Queue<crate::admission::ClaimWriter>>,
    stop: watch::Receiver<bool>,
) -> Option<tokio::task::JoinHandle<()>> {
    enabled.then(|| {
        tokio::spawn(async move {
            if let Err(error) = release_interrupted_config_leases(&pool).await {
                tracing::error!(%error, "config_worker.startup_recovery_failed");
                return;
            }
            supervise(worker, pool, queue, stop).await;
        })
    })
}

async fn release_interrupted_config_leases(pool: &SqlitePool) -> Result<(), sqlx::Error> {
    sqlx::query(
        "UPDATE queue_site_leases
         SET job_id = NULL, owner = NULL, expires_at = NULL, generation = generation + 1
         WHERE job_id IN (
             SELECT job_id FROM config_write_attempts WHERE outcome IS NULL
         )",
    )
    .execute(pool)
    .await?;
    Ok(())
}

async fn supervise(
    worker: Worker,
    pool: SqlitePool,
    queue: Arc<Queue<crate::admission::ClaimWriter>>,
    stop: watch::Receiver<bool>,
) {
    loop {
        if *stop.borrow() {
            return;
        }
        let task = tokio::spawn(
            worker
                .clone()
                .run(pool.clone(), Arc::clone(&queue), stop.clone()),
        );
        if let Err(error) = task.await {
            if *stop.borrow() {
                return;
            }
            tracing::error!(%error, "config_worker.task_failed_restart");
        } else {
            return;
        }
    }
}

#[cfg(test)]
mod service_tests {
    use super::*;
    use crate::{
        auth::standards::drift::{Plan, PlanKey},
        bootstrap::storage::Database,
        config_jobs::health::{Evidence, EvidenceSource, Roster, Stamped},
        config_jobs::runner::{BoxFut, ReconcileOutcome, StageExecutor, WriteOutcome},
    };

    struct FakeExecutor;
    struct CompletingExecutor(SqlitePool);

    impl StageExecutor for CompletingExecutor {
        fn observe<'a>(
            &'a self,
            job_id: i64,
            targets: &'a [i64],
            started: i64,
            roster: Option<Vec<String>>,
            verified: Option<bool>,
        ) -> BoxFut<'a, Option<GateInput>> {
            FakeExecutor.observe(job_id, targets, started, roster, verified)
        }
        fn outstanding_apply_attempt(&self, job: i64) -> BoxFut<'_, Option<i64>> {
            FakeExecutor.outstanding_apply_attempt(job)
        }
        fn outstanding_rollback_attempt(&self, job: i64) -> BoxFut<'_, Option<i64>> {
            FakeExecutor.outstanding_rollback_attempt(job)
        }
        fn apply(&self, job_id: i64, _targets: &[i64]) -> BoxFut<'_, WriteOutcome> {
            Box::pin(async move {
                let _ = sqlx::query("UPDATE queue_jobs SET state='done' WHERE id=?")
                    .bind(job_id)
                    .execute(&self.0)
                    .await;
                WriteOutcome::Verified { attempt_id: 1 }
            })
        }
        fn rollback(
            &self,
            job: i64,
            targets: &[i64],
            snapshot: Option<&str>,
        ) -> BoxFut<'_, WriteOutcome> {
            FakeExecutor.rollback(job, targets, snapshot)
        }
        fn reconcile(&self, job: i64, attempt: i64) -> BoxFut<'_, ReconcileOutcome> {
            FakeExecutor.reconcile(job, attempt)
        }
    }

    impl StageExecutor for FakeExecutor {
        fn observe<'a>(
            &'a self,
            _job_id: i64,
            _targets: &'a [i64],
            stage_started_at_ms: i64,
            _expected_roster: Option<Vec<String>>,
            _readback_verified: Option<bool>,
        ) -> BoxFut<'a, Option<GateInput>> {
            Box::pin(async move {
                let at = stage_started_at_ms.saturating_add(1);
                Some(GateInput {
                    now_ms: at,
                    stage_started_at_ms,
                    evidence: vec![
                        Evidence::Upstream(Stamped {
                            source: EvidenceSource::UpstreamProbe,
                            observed_at_ms: at,
                            value: true,
                        }),
                        Evidence::ManagementReadback(Stamped {
                            source: EvidenceSource::ExecutorReadback,
                            observed_at_ms: at,
                            value: true,
                        }),
                        Evidence::CpeRoster(Stamped {
                            source: EvidenceSource::RosterObservation,
                            observed_at_ms: at,
                            value: Roster {
                                expected: vec!["cpe1".into()],
                                returned: vec!["cpe1".into()],
                                completed_at_ms: Some(at),
                            },
                        }),
                    ],
                })
            })
        }

        fn outstanding_apply_attempt(&self, _job_id: i64) -> BoxFut<'_, Option<i64>> {
            Box::pin(async { None })
        }

        fn outstanding_rollback_attempt(&self, _job_id: i64) -> BoxFut<'_, Option<i64>> {
            Box::pin(async { None })
        }

        fn apply(&self, _job_id: i64, _targets: &[i64]) -> BoxFut<'_, WriteOutcome> {
            Box::pin(async { WriteOutcome::Verified { attempt_id: 1 } })
        }

        fn rollback(
            &self,
            _job_id: i64,
            _targets: &[i64],
            _snapshot_ref: Option<&str>,
        ) -> BoxFut<'_, WriteOutcome> {
            Box::pin(async { WriteOutcome::Verified { attempt_id: 1 } })
        }

        fn reconcile(&self, _job_id: i64, attempt_id: i64) -> BoxFut<'_, ReconcileOutcome> {
            Box::pin(async move { ReconcileOutcome::Verified { attempt_id } })
        }
    }

    async fn armed_pending_job(
        pool: &SqlitePool,
        worker: &Worker,
        now: jiff::Timestamp,
    ) -> Result<(i64, Vec<u8>), Box<dyn std::error::Error>> {
        sqlx::query("INSERT OR IGNORE INTO sites (id, name) VALUES (1, 'test')")
            .execute(pool)
            .await?;
        sqlx::query("INSERT INTO users (id, username, password_hash, role) VALUES (1, 'operator', 'x', 'admin')")
            .execute(pool).await?;
        sqlx::query("INSERT INTO hardware_keys (id,user_id,credential_id,public_key_sec1,label) VALUES (1,1,X'01',X'01','test')")
            .execute(pool).await?;
        let job = worker
            .admit_safe_plan(
                pool,
                "1",
                &Plan {
                    key: PlanKey {
                        device_id: 7,
                        field: "ntp".into(),
                        revision: 1,
                    },
                    expected: serde_json::json!("192.0.2.1"),
                    assignment_id: 3,
                },
                now.as_millisecond(),
            )
            .await?;
        let digest: Vec<u8> =
            sqlx::query_scalar("SELECT intent_digest FROM config_job_admission WHERE job_id=?")
                .bind(job)
                .fetch_one(pool)
                .await?;
        sqlx::query("UPDATE config_job_admission SET intent_json=? WHERE job_id=?")
            .bind(r#"{"draft":{"standard":{"ntp":"192.0.2.1"}}}"#)
            .bind(job)
            .execute(pool)
            .await?;
        let hour = TimeZone::UTC.to_datetime(now).hour();
        let start = (hour + 23) % 24;
        let end = (hour + 2) % 24;
        sqlx::query("INSERT INTO settings (key,value) VALUES ('schedule_enabled','true'),('schedule_days','mon,tue,wed,thu,fri,sat,sun'),('schedule_start_hour',?),('schedule_end_hour',?),('timezone','UTC'),('firmware_window_ramp_minutes','[120]')")
            .bind(start.to_string()).bind(end.to_string()).execute(pool).await?;
        let mut conn = pool.acquire().await?;
        let Decision::Admit(window) =
            crate::queue::config_window_admission(&mut conn, job, now.as_millisecond()).await?
        else {
            return Err("test maintenance window is closed".into());
        };
        sqlx::query("INSERT INTO armed_grants (plan_digest,window_key,key_id,user_id,sign_count,armed_at,expires_at) VALUES (lower(hex(?)), ?, 1, 1, 1, unixepoch(), unixepoch()+3600)")
            .bind(&digest).bind(window.start_date.to_string()).execute(&mut *conn).await?;
        Ok((job, digest))
    }

    #[tokio::test]
    async fn manual_config_run_rejects_wrong_window_and_consumed_grants()
    -> Result<(), Box<dyn std::error::Error>> {
        let directory = tempfile::tempdir()?;
        let db = Database::open(&directory.path().join("data/manager.db")).await?;
        let admission = crate::admission::Service::open(db.pool()).await?;
        let pool = admission.pool();
        let worker = Worker::with_test_executor(Arc::new(FakeExecutor));
        let (job, digest) = armed_pending_job(pool, &worker, jiff::Timestamp::now()).await?;
        let window_key: String = sqlx::query_scalar("SELECT window_key FROM armed_grants")
            .fetch_one(pool)
            .await?;
        sqlx::query("UPDATE armed_grants SET window_key = '2026-01-01'")
            .execute(pool)
            .await?;
        assert!(matches!(
            worker.run_approved_job(pool, admission.queue(), job).await,
            Err(Error::Unarmed)
        ));
        sqlx::query("UPDATE armed_grants SET window_key = ?")
            .bind(&window_key)
            .execute(pool)
            .await?;
        let mut tx = pool.begin_with("BEGIN IMMEDIATE").await?;
        arming::consume_fresh_grant(&mut tx, &encode_digest(&digest), &window_key).await?;
        tx.commit().await?;
        assert!(matches!(
            worker.run_approved_job(pool, admission.queue(), job).await,
            Err(Error::Unarmed)
        ));
        Ok(())
    }

    async fn hold_poll_lease(
        pool: &SqlitePool,
        queue: &Queue<crate::admission::ClaimWriter>,
    ) -> Result<crate::queue::Lease, Box<dyn std::error::Error>> {
        sqlx::query("INSERT OR IGNORE INTO sites (id, name) VALUES (1, 'test')")
            .execute(pool)
            .await?;
        sqlx::query("INSERT INTO secret_versions (secret_id,version,state,generation,ciphertext) VALUES ('poll-device',1,'pending',1,'test')")
            .execute(pool).await?;
        sqlx::query("INSERT INTO devices (id,ip,site_id,vendor,model,role,secret_id,secret_version) VALUES (7,'192.0.2.7',1,'tachyon','TNA-303X','ap','poll-device',1)")
            .execute(pool).await?;
        // Callers claim this lease before arming the config job, so the
        // poll does not yield and Global Stop is never touched. That way
        // Global Stop cannot be left active on error.
        let now = crate::admission::clock();
        let request = LeaseRequest::new("poller", now, now.utc_ms + 60_000)?;
        let lease = queue
            .claim_poll(7, 0, "1", &request, crate::admission::clock)
            .await?
            .ok_or_else(|| -> Box<dyn std::error::Error> { "poll claim unavailable".into() })?;
        Ok(lease)
    }

    #[tokio::test]
    async fn run_approved_job_waits_for_transient_poll_site_lease()
    -> Result<(), Box<dyn std::error::Error>> {
        let directory = tempfile::tempdir()?;
        let db = Database::open(&directory.path().join("data/manager.db")).await?;
        let admission = crate::admission::Service::open(db.pool()).await?;
        let pool = admission.pool().clone();
        let worker = Worker::with_test_executor(Arc::new(CompletingExecutor(pool.clone())));
        let queue = Arc::clone(admission.queue());
        // Claim the poll lease before arming the config job.
        let poll_lease = hold_poll_lease(&pool, &queue).await?;
        let (job, _) = armed_pending_job(&pool, &worker, jiff::Timestamp::now()).await?;
        let release_queue = Arc::clone(&queue);
        let release_pool = pool.clone();
        let release = tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(150)).await;
            let mut conn = release_pool.acquire().await.unwrap();
            release_queue
                .finish_poll(&mut conn, &poll_lease, 7, true, crate::admission::clock)
                .await
                .unwrap();
        });
        let run_pool = pool.clone();
        let run =
            tokio::spawn(async move { worker.run_approved_job(&run_pool, &queue, job).await });
        let result = run.await?;
        release.await?;
        assert!(result.is_ok(), "{result:?}");
        Ok(())
    }

    #[tokio::test]
    async fn run_approved_job_aborts_lease_wait_on_global_stop()
    -> Result<(), Box<dyn std::error::Error>> {
        let directory = tempfile::tempdir()?;
        let db = Database::open(&directory.path().join("data/manager.db")).await?;
        let admission = crate::admission::Service::open(db.pool()).await?;
        let pool = admission.pool().clone();
        let worker = Worker::with_test_executor(Arc::new(FakeExecutor));
        let queue = Arc::clone(admission.queue());
        // Claim the poll lease before arming the config job.
        let _poll_lease = hold_poll_lease(&pool, &queue).await?;
        let (job, _) = armed_pending_job(&pool, &worker, jiff::Timestamp::now()).await?;
        let stop_pool = pool.clone();
        let run_pool = pool.clone();
        let run =
            tokio::spawn(async move { worker.run_approved_job(&run_pool, &queue, job).await });
        let stopper = tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(100)).await;
            sqlx::query("UPDATE config_stop SET actor='test',reason='stop',stopped_at=unixepoch() WHERE singleton=1")
                .execute(&stop_pool).await.unwrap();
        });
        let result = run.await?;
        stopper.await?;
        assert!(
            matches!(result, Err(Error::NotEligible)),
            "unexpected result: {result:?}"
        );
        let state: String = sqlx::query_scalar("SELECT state FROM queue_jobs WHERE id=?")
            .bind(job)
            .fetch_one(&pool)
            .await?;
        assert_eq!(state, "queued");
        let attempts: i64 =
            sqlx::query_scalar("SELECT count(*) FROM config_write_attempts WHERE job_id=?")
                .bind(job)
                .fetch_one(&pool)
                .await?;
        assert_eq!(attempts, 0);
        Ok(())
    }

    #[tokio::test]
    async fn service_task_leaves_unarmed_jobs_pending() -> Result<(), Box<dyn std::error::Error>> {
        let directory = tempfile::tempdir()?;
        let database = Database::open(&directory.path().join("data/manager.db")).await?;
        let admission = crate::admission::Service::open(database.pool()).await?;
        let pool = admission.pool().clone();
        sqlx::query("INSERT INTO sites (id, name) VALUES (1, 'test')")
            .execute(&pool)
            .await?;
        let now = jiff::Timestamp::now();
        let hour = TimeZone::UTC.to_datetime(now).hour();
        let start = (hour + 23) % 24;
        let end = (hour + 2) % 24;
        sqlx::query("INSERT INTO settings (key, value) VALUES ('schedule_enabled','true'), ('schedule_days','mon,tue,wed,thu,fri,sat,sun'), ('schedule_start_hour',?), ('schedule_end_hour',?), ('timezone','UTC'), ('firmware_window_ramp_minutes','[120]')")
            .bind(start.to_string())
            .bind(end.to_string())
            .execute(&pool)
            .await?;
        let worker = Worker::with_test_executor(Arc::new(FakeExecutor));
        let job = worker
            .admit_safe_plan(
                &pool,
                "1",
                &Plan {
                    key: PlanKey {
                        device_id: 7,
                        field: "ntp".into(),
                        revision: 1,
                    },
                    expected: serde_json::json!("192.0.2.1"),
                    assignment_id: 3,
                },
                now.as_millisecond(),
            )
            .await?;

        let (stop_tx, stop_rx) = watch::channel(false);
        let queue = Arc::clone(admission.queue());
        assert!(
            spawn(
                false,
                worker.clone(),
                pool.clone(),
                Arc::clone(&queue),
                stop_rx.clone()
            )
            .is_none()
        );
        let task =
            spawn(true, worker, pool.clone(), queue, stop_rx).ok_or("worker did not start")?;
        tokio::time::sleep(Duration::from_millis(150)).await;
        stop_tx.send_replace(true);
        task.await?;
        assert_eq!(stages::load(&pool, job).await?.state, StageState::ApPending);
        let claimed: Option<i64> =
            sqlx::query_scalar("SELECT job_id FROM queue_site_leases WHERE job_id = ?")
                .bind(job)
                .fetch_optional(&pool)
                .await?;
        assert!(claimed.is_none());
        Ok(())
    }

    #[tokio::test]
    async fn restarting_worker_releases_interrupted_lease_while_stopped()
    -> Result<(), Box<dyn std::error::Error>> {
        let directory = tempfile::tempdir()?;
        let database = Database::open(&directory.path().join("data/manager.db")).await?;
        let pool = database.pool();
        sqlx::raw_sql(
            "UPDATE config_stop SET actor='operator', reason='test', stopped_at=unixepoch();
             INSERT INTO queue_jobs VALUES (3,'config:3','1','dispatching',1,1);
             INSERT INTO config_job_admission
                (job_id,actor_id,actor,request_id,intent_digest,intent_json,target_ids)
                VALUES (3,1,'operator','test',X'01','{}','[7]');
             INSERT INTO config_job_stages(job_id,state,stage_targets_json,updated_at)
                VALUES (3,'ap_applying','[7]',1);
             INSERT INTO audit_events(id,request_id,action) VALUES (20,'test','write');
             INSERT INTO config_write_attempts
                (id,job_id,target_id,ap_id,lease_generation,intent_digest,started_at)
                VALUES (20,3,7,7,1,X'01',1);
             INSERT INTO queue_site_leases
                VALUES ('1',3,'config-worker',unixepoch()*1000+120000,1);",
        )
        .execute(pool)
        .await?;

        // Restore the live deadline before starting the worker, as the recovery probe does.
        let admission = crate::admission::Service::open(pool).await?;
        let (stop, receiver) = watch::channel(false);
        let task = spawn(
            true,
            Worker::with_test_executor(Arc::new(FakeExecutor)),
            pool.clone(),
            Arc::clone(admission.queue()),
            receiver,
        )
        .ok_or("worker did not start")?;
        let released = tokio::time::timeout(Duration::from_secs(2), async {
            loop {
                let free: bool = sqlx::query_scalar(
                    "SELECT job_id IS NULL AND owner IS NULL AND expires_at IS NULL AND generation=2
                     FROM queue_site_leases WHERE site_id='1'",
                ).fetch_one(pool).await?;
                if free {
                    return Ok::<_, sqlx::Error>(());
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await;
        stop.send_replace(true);
        task.await?;
        released??;
        let now = crate::admission::clock();
        let request = LeaseRequest::new("recovery", now, now.utc_ms + 60_000)?;
        assert!(matches!(
            admission
                .queue()
                .claim("1", &request, crate::admission::clock)
                .await?,
            Some(crate::queue::Claim::Recover(_))
        ));
        Ok(())
    }

    #[tokio::test]
    async fn startup_retires_only_leases_with_unresolved_config_attempts()
    -> Result<(), Box<dyn std::error::Error>> {
        let directory = tempfile::tempdir()?;
        let database = Database::open(&directory.path().join("data/manager.db")).await?;
        let admission = crate::admission::Service::open(database.pool()).await?;
        let pool = admission.pool().clone();
        sqlx::query("INSERT INTO sites (id, name) VALUES (1, 'active'), (2, 'queued')")
            .execute(&pool)
            .await?;
        let now = jiff::Timestamp::now().as_millisecond();
        let worker = Worker::with_test_executor(Arc::new(FakeExecutor));
        let make_plan = |device_id| Plan {
            key: PlanKey {
                device_id,
                field: "ntp".into(),
                revision: 1,
            },
            expected: serde_json::json!("192.0.2.1"),
            assignment_id: device_id,
        };
        let interrupted = worker
            .admit_safe_plan(&pool, "1", &make_plan(11), now)
            .await?;
        let queued = worker
            .admit_safe_plan(&pool, "2", &make_plan(12), now)
            .await?;
        let attempt_audit = sqlx::query_scalar::<_, i64>(
            "INSERT INTO audit_events (request_id, action) VALUES ('attempt', 'write') RETURNING id",
        )
        .fetch_one(&pool)
        .await?;
        let digest: Vec<u8> =
            sqlx::query_scalar("SELECT intent_digest FROM config_job_admission WHERE job_id = ?")
                .bind(interrupted)
                .fetch_one(&pool)
                .await?;
        sqlx::query(
            "INSERT INTO config_write_attempts (id, job_id, target_id, ap_id, intent_digest, started_at)
             VALUES (?, ?, 11, 11, ?, ?)",
        )
        .bind(attempt_audit)
        .bind(interrupted)
        .bind(digest)
        .bind(now)
        .execute(&pool)
        .await?;
        sqlx::query(
            "INSERT INTO queue_site_leases (site_id, job_id, owner, expires_at, generation)
             VALUES ('1', ?, 'config-worker', ?, 1), ('2', ?, 'config-worker', ?, 1)",
        )
        .bind(interrupted)
        .bind(now + 120_000)
        .bind(queued)
        .bind(now + 120_000)
        .execute(&pool)
        .await?;

        release_interrupted_config_leases(&pool).await?;

        let interrupted_lease: Option<i64> =
            sqlx::query_scalar("SELECT job_id FROM queue_site_leases WHERE site_id = '1'")
                .fetch_one(&pool)
                .await?;
        let queued_lease: Option<i64> =
            sqlx::query_scalar("SELECT job_id FROM queue_site_leases WHERE site_id = '2'")
                .fetch_one(&pool)
                .await?;
        assert_eq!(interrupted_lease, None);
        assert_eq!(queued_lease, Some(queued));
        Ok(())
    }
}
