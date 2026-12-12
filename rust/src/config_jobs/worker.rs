use std::{num::NonZeroUsize, sync::Arc, time::Duration};

use axum::{
    Extension, Json, Router,
    extract::{Path, State},
    http::StatusCode,
    response::IntoResponse,
    routing::post,
};
use jiff::{civil::Weekday, tz::TimeZone};
use tokio::{sync::watch, time::MissedTickBehavior};

use crate::{
    config_jobs::{
        health::{GateConfig, GateInput},
        runner::{self, RunWindowChecks, RunnerOutcome, StageExecutor},
        stages::{self, StageState},
    },
    queue::{ClaimAudit, ClockReading, LeaseRequest, Queue, windows::WindowSettings},
};
use sqlx::{Row, SqlitePool, sqlite::SqliteRow};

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
        only_job: Option<i64>,
    ) -> Result<(), Error> {
        let Some(_) = self.executor.as_deref() else {
            return Err(Error::MissingExecutor);
        };
        let stages = stages::list_active(pool).await?;
        let checks = DatabaseChecks { pool };
        for stage in stages {
            if only_job.is_some_and(|job_id| job_id != stage.job_id) {
                continue;
            }
            if matches!(stage.state, StageState::Held | StageState::Complete) {
                continue;
            }
            let config = gate_config_for_job(pool, stage.job_id).await?;
            let Some((site_id, created_at, digest)) = sqlx::query_as::<_, (String, i64, Vec<u8>)>(
                "SELECT j.site_id, j.created_at, a.intent_digest FROM queue_jobs j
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
            if (stopped || !has_active_grant(pool, &digest).await?) && !unresolved {
                continue;
            }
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
        let digest: Option<Vec<u8>> = sqlx::query_scalar(
            "SELECT a.intent_digest FROM config_job_admission a JOIN queue_jobs j ON j.id = a.job_id
             JOIN config_job_stages s ON s.job_id = a.job_id
             WHERE a.job_id = ? AND a.cancelled_at IS NULL AND j.state = 'queued' AND s.state = 'ap_pending'",
        )
        .bind(job_id)
        .fetch_optional(pool)
        .await?;
        let Some(digest) = digest else {
            return Err(Error::NotEligible);
        };
        let mut digest_hex = String::with_capacity(64);
        for byte in digest {
            use std::fmt::Write as _;
            write!(&mut digest_hex, "{byte:02x}").map_err(|_| Error::NotEligible)?;
        }
        let armed = has_active_grant_hex(pool, &digest_hex).await?;
        if !armed {
            return Err(Error::Unarmed);
        }
        self.run_once(pool, queue, Some(job_id)).await?;
        let state: Option<String> = sqlx::query_scalar("SELECT state FROM queue_jobs WHERE id = ?")
            .bind(job_id)
            .fetch_optional(pool)
            .await?;
        if state.as_deref() == Some("done")
            && stages::load(pool, job_id).await?.state == StageState::Complete
        {
            Ok(())
        } else {
            Err(Error::NotEligible)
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

async fn has_active_grant(pool: &SqlitePool, digest: &[u8]) -> Result<bool, sqlx::Error> {
    let mut digest_hex = String::with_capacity(digest.len() * 2);
    for byte in digest {
        use std::fmt::Write as _;
        let _ = write!(&mut digest_hex, "{byte:02x}");
    }
    has_active_grant_hex(pool, &digest_hex).await
}

async fn has_active_grant_hex(pool: &SqlitePool, digest: &str) -> Result<bool, sqlx::Error> {
    sqlx::query_scalar(
        "SELECT EXISTS(SELECT 1 FROM armed_grants g
         JOIN hardware_keys k ON k.id = g.key_id AND k.revoked_at IS NULL
         JOIN users u ON u.id = g.user_id AND u.enabled = 1
         WHERE g.plan_digest = ? AND g.revoked_at IS NULL AND g.expires_at > unixepoch())",
    )
    .bind(digest)
    .fetch_one(pool)
    .await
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

#[derive(Clone)]
struct RunState {
    worker: Worker,
    pool: SqlitePool,
    queue: Arc<Queue<crate::admission::ClaimWriter>>,
}

pub(crate) fn admin_router(
    worker: Worker,
    pool: SqlitePool,
    queue: Arc<Queue<crate::admission::ClaimWriter>>,
) -> Router {
    Router::new()
        .route("/api/config-jobs/{id}/run", post(run_approved))
        .with_state(RunState {
            worker,
            pool,
            queue,
        })
}

async fn run_approved(
    State(state): State<RunState>,
    Extension(_admin): Extension<crate::auth::Admin>,
    Path(job_id): Path<i64>,
) -> impl IntoResponse {
    match state
        .worker
        .run_approved_job(&state.pool, &state.queue, job_id)
        .await
    {
        Ok(()) => (
            StatusCode::OK,
            Json(serde_json::json!({"job_id": job_id, "state": "done"})),
        ),
        Err(Error::Unarmed) => (
            StatusCode::CONFLICT,
            Json(
                serde_json::json!({"detail": "Arm this configuration job with a hardware key before running it."}),
            ),
        ),
        Err(Error::NotEligible) => (
            StatusCode::CONFLICT,
            Json(
                serde_json::json!({"detail": "This configuration job is not eligible to run now."}),
            ),
        ),
        Err(error) => {
            tracing::error!(%error, job_id, "config_worker.manual_run_failed");
            (
                StatusCode::SERVICE_UNAVAILABLE,
                Json(serde_json::json!({"detail": "The configuration job could not run."})),
            )
        }
    }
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
        config_jobs::runner::{BoxFut, ReconcileOutcome, StageExecutor, WriteOutcome},
    };

    struct FakeExecutor;

    impl StageExecutor for FakeExecutor {
        fn observe<'a>(
            &'a self,
            _job_id: i64,
            _targets: &'a [i64],
            _stage_started_at_ms: i64,
            _expected_roster: Option<Vec<String>>,
            _readback_verified: Option<bool>,
        ) -> BoxFut<'a, Option<GateInput>> {
            Box::pin(async { None })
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
