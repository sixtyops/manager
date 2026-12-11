#![cfg_attr(
    not(test),
    allow(
        dead_code,
        reason = "The worker remains default-off until health evidence is available"
    )
)]

use std::{num::NonZeroUsize, sync::Arc, time::Duration};

use jiff::{civil::Weekday, tz::TimeZone};
use tokio::{sync::watch, time::MissedTickBehavior};

use crate::{
    auth::standards::drift::Plan,
    config_jobs::{
        health::{GateConfig, GateInput},
        runner::{self, RunWindowChecks, RunnerOutcome, StageExecutor},
        scheduler,
        stages::{self, StageState},
    },
    queue::{ClaimAudit, ClockReading, LeaseRequest, Queue, windows::WindowSettings},
};
use sqlx::{Row, SqlitePool, sqlite::SqliteRow};

const STALE_SCHEDULED_NTP_AFTER_MS: i64 = 30 * 60 * 1_000;

/// The mounted, bounded scheduled config worker.
#[derive(Clone)]
pub(crate) struct Worker {
    executor: Option<Arc<dyn StageExecutor>>,
}

#[derive(Debug, thiserror::Error)]
pub(crate) enum Error {
    #[error("The configuration worker has no executor.")]
    MissingExecutor,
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
    /// Construct a worker without an executor.
    pub(crate) const fn production() -> Self {
        Self { executor: None }
    }

    pub(crate) fn with_production_executor(
        pool: SqlitePool,
        queue: Arc<Queue<crate::admission::ClaimWriter>>,
        store: crate::recovery::SecretStore,
    ) -> Self {
        Self {
            executor: Some(Arc::new(
                crate::config_jobs::ntp_executor::NtpExecutor::new(pool, queue, store),
            )),
        }
    }

    #[cfg(test)]
    pub(crate) fn with_test_executor(executor: Arc<dyn StageExecutor>) -> Worker {
        Worker {
            executor: Some(executor),
        }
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
                    if let Err(error) = self.run_once(&pool, &queue).await {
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
    pub(crate) async fn run_once(
        &self,
        pool: &SqlitePool,
        queue: &Queue<crate::admission::ClaimWriter>,
    ) -> Result<(), Error> {
        let Some(_) = self.executor.as_deref() else {
            return Err(Error::MissingExecutor);
        };
        for job_id in stale_scheduled_ntp_jobs(pool, crate::admission::clock().utc_ms).await? {
            tracing::error!(name: "config_job.ntp.stale", job_id, stale_after_ms = STALE_SCHEDULED_NTP_AFTER_MS, "config_job.ntp.stale");
        }
        let stages = stages::list_active(pool).await?;
        let checks = FailClosedChecks;
        let config = GateConfig::default();
        for stage in stages {
            if matches!(stage.state, StageState::Held | StageState::Complete) {
                continue;
            }
            let Some((site_id, created_at)) = sqlx::query_as::<_, (String, i64)>(
                "SELECT site_id, created_at FROM queue_jobs WHERE id = ? AND state IN ('queued', 'uncertain')",
            ).bind(stage.job_id).fetch_optional(pool).await? else { continue; };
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

    pub(crate) async fn admit_safe_plan(
        &self,
        pool: &SqlitePool,
        site_id: &str,
        plan: &Plan,
        now_ms: i64,
    ) -> Result<i64, scheduler::Error> {
        scheduler::admit_safe_plan(pool, site_id, plan, now_ms).await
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

async fn stale_scheduled_ntp_jobs(pool: &SqlitePool, now_ms: i64) -> Result<Vec<i64>, sqlx::Error> {
    Ok(sqlx::query_scalar(
        "SELECT s.job_id FROM config_job_stages s
         JOIN config_job_admission a ON a.job_id = s.job_id
         JOIN queue_jobs q ON q.id = s.job_id
         WHERE a.actor = 'scheduler' AND json_extract(a.intent_json, '$[1]') = 'ntp'
           AND s.state NOT IN ('held', 'complete')
           AND q.state IN ('queued', 'uncertain') AND s.updated_at <= ?
         ORDER BY s.job_id",
    )
    .bind(now_ms.saturating_sub(STALE_SCHEDULED_NTP_AFTER_MS))
    .fetch_all(pool)
    .await?)
}

struct FailClosedChecks;
impl RunWindowChecks for FailClosedChecks {
    fn current_revision(&self, _job_id: i64) -> runner::BoxFut<'_, bool> {
        Box::pin(async { false })
    }
    fn write_permitted(&self, _lease: &crate::queue::Lease) -> runner::BoxFut<'_, bool> {
        Box::pin(async { false })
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
    enabled.then(|| tokio::spawn(supervise(worker, pool, queue, stop)))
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

    #[tokio::test]
    async fn stale_scheduled_ntp_alert_uses_the_stage_success_freshness_threshold()
    -> Result<(), Box<dyn std::error::Error>> {
        let directory = tempfile::tempdir()?;
        let database = Database::open(&directory.path().join("data/manager.db")).await?;
        let pool = database.pool().clone();
        sqlx::query("INSERT INTO sites (id, name) VALUES (1, 'test')")
            .execute(&pool)
            .await?;
        let job = scheduler::admit_safe_plan(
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
            1,
        )
        .await?;
        sqlx::query("UPDATE config_job_stages SET updated_at = 1 WHERE job_id = ?")
            .bind(job)
            .execute(&pool)
            .await?;

        assert!(
            stale_scheduled_ntp_jobs(&pool, STALE_SCHEDULED_NTP_AFTER_MS - 1)
                .await?
                .is_empty()
        );
        assert_eq!(
            stale_scheduled_ntp_jobs(&pool, STALE_SCHEDULED_NTP_AFTER_MS + 1).await?,
            [job]
        );
        Ok(())
    }

    impl StageExecutor for FakeExecutor {
        fn outstanding_apply_attempt(&self, _job_id: i64) -> BoxFut<'_, Option<i64>> {
            Box::pin(async { None })
        }

        fn outstanding_rollback_attempt(&self, _job_id: i64) -> BoxFut<'_, Option<i64>> {
            Box::pin(async { None })
        }

        fn apply(&self, _job_id: i64, _targets: &[i64]) -> BoxFut<'_, Option<WriteOutcome>> {
            Box::pin(async { Some(WriteOutcome::Verified { attempt_id: 1 }) })
        }

        fn rollback(
            &self,
            _job_id: i64,
            _targets: &[i64],
            _snapshot_ref: Option<&str>,
        ) -> BoxFut<'_, Option<WriteOutcome>> {
            Box::pin(async { Some(WriteOutcome::Verified { attempt_id: 1 }) })
        }

        fn reconcile(&self, _job_id: i64, attempt_id: i64) -> BoxFut<'_, ReconcileOutcome> {
            Box::pin(async move { ReconcileOutcome::Verified { attempt_id } })
        }
    }

    #[tokio::test]
    async fn service_task_admits_runs_and_stops_through_mounted_worker()
    -> Result<(), Box<dyn std::error::Error>> {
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
        tokio::time::timeout(Duration::from_secs(3), async {
            loop {
                let claimed: Option<i64> =
                    sqlx::query_scalar("SELECT job_id FROM queue_site_leases WHERE job_id = ?")
                        .bind(job)
                        .fetch_optional(&pool)
                        .await
                        .unwrap_or(None);
                if claimed == Some(job) {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        })
        .await?;
        stop_tx.send_replace(true);
        task.await?;
        assert_eq!(stages::load(&pool, job).await?.state, StageState::Held);
        Ok(())
    }
}
