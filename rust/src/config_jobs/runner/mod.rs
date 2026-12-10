// used by B8c part 3 executor integration
#![cfg_attr(
    not(test),
    allow(
        dead_code,
        reason = "B8c part 3 keeps the executor seam local until integration"
    )
)]

//! Stage runner: every device write goes through [`StageExecutor`], the
//! seam for the existing config executor (permits, per-AP reservation,
//! write attempt record, read-back, reconciliation). This module never
//! calls a device API. Attempt IDs and rollback progress persist in the
//! part 1 tables plus migration 0028 columns.

use std::future::Future;
use std::pin::Pin;

use sqlx::SqlitePool;

use crate::config_jobs::health::{
    self, CheckKind, Evidence, EvidenceSource, GateConfig, GateInput, Outcome, StageKind, Stamped,
};
use crate::config_jobs::stages::{self, StageState};
use crate::queue::{
    ClaimAudit, ClockReading, DispatchFence, Lease, LeaseRequest, Queue, ScheduledClaim,
    Transition, windows::WindowSettings,
};

pub(crate) type BoxFut<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

/// Result of an executor write, with its full read-back verdict.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[allow(
    dead_code,
    reason = "B8c part 3 executor result variants are implemented by its integration adapter"
)]
pub(crate) enum WriteOutcome {
    Verified {
        attempt_id: i64,
    },
    /// Response lost or unknown: never re-write, reconcile instead.
    Uncertain {
        attempt_id: i64,
    },
    /// Known failure with read-back evidence.
    Failed {
        attempt_id: i64,
    },
}
impl WriteOutcome {
    pub(crate) const fn attempt_id(self) -> i64 {
        match self {
            Self::Verified { attempt_id }
            | Self::Uncertain { attempt_id }
            | Self::Failed { attempt_id } => attempt_id,
        }
    }
    pub(crate) const fn verified(self) -> bool {
        matches!(self, Self::Verified { .. })
    }
}

/// Fresh read-back verdict for an outstanding attempt (reconciliation).
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[allow(
    dead_code,
    reason = "B8c part 3 reconciliation variants are implemented by its integration adapter"
)]
pub(crate) enum ReconcileOutcome {
    Verified { attempt_id: i64 },
    NoEffect { attempt_id: i64 },
    StillUnknown { attempt_id: i64 },
    Failed { attempt_id: i64 },
}
/// The existing config executor, behind a seam the stage runner owns.
/// Production wiring binds these to `Queue::dispatch_config` /
/// `reconcile_config` (permit, reservation, attempt record, read-back);
/// tests bind a fake. Rollback receives only the failed stage's targets
/// and the stored pre-stage snapshot reference.
pub(crate) trait StageExecutor: Send + Sync {
    /// Return the durable apply attempt dispatched for this job, if any.
    fn outstanding_apply_attempt(&self, job_id: i64) -> BoxFut<'_, Option<i64>>;
    /// Return the durable rollback attempt dispatched for this job, if any.
    fn outstanding_rollback_attempt(&self, job_id: i64) -> BoxFut<'_, Option<i64>>;
    fn apply<'a>(&'a self, job_id: i64, targets: &'a [i64]) -> BoxFut<'a, Option<WriteOutcome>>;
    fn apply_authorized<'a>(
        &'a self,
        job_id: i64,
        targets: &'a [i64],
        _lease: &'a Lease,
        _fence: &'a DispatchFence<'_>,
    ) -> BoxFut<'a, Option<WriteOutcome>> {
        self.apply(job_id, targets)
    }
    fn rollback(
        &self,
        job_id: i64,
        targets: &[i64],
        snapshot_ref: Option<&str>,
    ) -> BoxFut<'_, Option<WriteOutcome>>;
    fn reconcile(&self, job_id: i64, attempt_id: i64) -> BoxFut<'_, ReconcileOutcome>;
}

pub(crate) trait RunWindowChecks: Send + Sync {
    fn current_revision(&self, job_id: i64) -> BoxFut<'_, bool>;
    fn write_permitted(&self, lease: &Lease) -> BoxFut<'_, bool>;
}

#[derive(Debug, thiserror::Error)]
pub(crate) enum Error {
    #[error("Stage is not ready for dispatch.")]
    NotReady,
    #[error("Gate does not allow dispatch.")]
    GateBlocked,
    #[error(transparent)]
    Stage(#[from] stages::Error),
    #[error(transparent)]
    Database(#[from] sqlx::Error),
    #[error(transparent)]
    Queue(#[from] crate::queue::QueueError),
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum RunnerOutcome {
    Passed,
    Held,
    RolledBack,
    Paused,
    Reconciled,
}

/// Claim and run one staged job in a scheduled window. Recovery claims only
/// reconcile durable attempts. A new dispatch requires a current revision and
/// a valid write permit.
#[expect(
    clippy::too_many_arguments,
    reason = "The worker boundary receives the queue, lease, window, and stage evidence explicitly"
)]
pub(crate) async fn run_window<A: ClaimAudit>(
    pool: &SqlitePool,
    queue: &Queue<A>,
    exec: &dyn StageExecutor,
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
    let claim = queue
        .claim_scheduled(site_id, job_id, lease_request, &clock, settings)
        .await?;
    match claim {
        ScheduledClaim::Ready { lease, window } => {
            let stage = stages::load(pool, job_id).await?;
            if matches!(
                stage.state,
                StageState::ApApplying
                    | StageState::ApVerifying
                    | StageState::SiteApplying
                    | StageState::SiteVerifying
                    | StageState::FleetApplying
                    | StageState::FleetVerifying
                    | StageState::RollbackPending
                    | StageState::RollbackVerifying
                    | StageState::Paused
            ) {
                let result =
                    reconcile_outstanding(pool, exec, config, job_id, targets, preflight).await;
                queue
                    .transition(&lease, clock, Transition::RequireRecovery)
                    .await?;
                return result.map(Some);
            }
            if clock().utc_ms >= window.cutoff_utc_ms
                || !checks.current_revision(job_id).await
                || !checks.write_permitted(&lease).await
            {
                return Ok(Some(RunnerOutcome::Held));
            }
            let request = stage_request(StageKind::Ap, job_id, targets, preflight, postflight);
            if targets.len() != 1 {
                return Ok(Some(RunnerOutcome::Held));
            }
            let target_id = targets[0];
            let Some(ap_id) = sqlx::query_scalar::<_, i64>(
                "SELECT COALESCE(parent_device_id, id) FROM devices WHERE id = ?",
            )
            .bind(target_id)
            .fetch_optional(pool)
            .await?
            else {
                return Ok(Some(RunnerOutcome::Held));
            };
            let (intent_digest, restore_epoch) = queue.dispatch_context(&lease).await?;
            let fence = DispatchFence {
                ap_id,
                intent_digest: &intent_digest,
                restore_epoch,
            };
            return apply_stage_authorized(pool, exec, config, request, &lease, &fence)
                .await
                .map(Some);
        }
        ScheduledClaim::Recover(lease) => {
            let result =
                reconcile_outstanding(pool, exec, config, job_id, targets, preflight).await;
            queue
                .transition(&lease, clock, Transition::RequireRecovery)
                .await?;
            result.map(Some)
        }
        ScheduledClaim::Deferred { .. }
        | ScheduledClaim::Disabled
        | ScheduledClaim::Unavailable => Ok(None),
    }
}

fn pending(kind: StageKind) -> StageState {
    match kind {
        StageKind::Ap => StageState::ApPending,
        StageKind::Site => StageState::SitePending,
        StageKind::Fleet => StageState::FleetPending,
    }
}
fn applying(kind: StageKind) -> StageState {
    match kind {
        StageKind::Ap => StageState::ApApplying,
        StageKind::Site => StageState::SiteApplying,
        StageKind::Fleet => StageState::FleetApplying,
    }
}
fn verifying(kind: StageKind) -> StageState {
    match kind {
        StageKind::Ap => StageState::ApVerifying,
        StageKind::Site => StageState::SiteVerifying,
        StageKind::Fleet => StageState::FleetVerifying,
    }
}
fn kind_of(state: StageState) -> Option<StageKind> {
    match state {
        StageState::ApPending
        | StageState::ApApplying
        | StageState::ApVerifying
        | StageState::ApPassed => Some(StageKind::Ap),
        StageState::SitePending
        | StageState::SiteApplying
        | StageState::SiteVerifying
        | StageState::SitePassed => Some(StageKind::Site),
        StageState::FleetPending | StageState::FleetApplying | StageState::FleetVerifying => {
            Some(StageKind::Fleet)
        }
        _ => None,
    }
}

async fn paused_kind(pool: &SqlitePool, job_id: i64) -> Result<Option<StageKind>, Error> {
    let previous: Option<String> = sqlx::query_scalar(
        "SELECT from_state FROM config_stage_events WHERE job_id = ? AND to_state = 'paused' ORDER BY id DESC LIMIT 1",
    )
    .bind(job_id)
    .fetch_optional(pool)
    .await?;
    Ok(previous
        .and_then(|state| StageState::parse(&state).ok())
        .and_then(kind_of))
}

async fn persist_attempt(
    pool: &SqlitePool,
    job_id: i64,
    column: &str,
    id: i64,
) -> Result<(), Error> {
    let query = match column {
        "apply_attempt_id" => {
            sqlx::query("UPDATE config_job_stages SET apply_attempt_id = ? WHERE job_id = ?")
        }
        "rollback_attempt_id" => {
            sqlx::query("UPDATE config_job_stages SET rollback_attempt_id = ? WHERE job_id = ?")
        }
        _ => return Err(Error::NotReady),
    };
    query.bind(id).bind(job_id).execute(pool).await?;
    Ok(())
}

async fn attempts(pool: &SqlitePool, job_id: i64) -> Result<(Option<i64>, Option<i64>), Error> {
    Ok(sqlx::query_as::<_, (Option<i64>, Option<i64>)>(
        "SELECT apply_attempt_id, rollback_attempt_id FROM config_job_stages WHERE job_id = ?",
    )
    .bind(job_id)
    .fetch_one(pool)
    .await?)
}

async fn transition(
    pool: &SqlitePool,
    job_id: i64,
    to: StageState,
    detail: &str,
) -> Result<(), Error> {
    Ok(stages::transition(pool, job_id, to, detail).await?)
}

async fn reconcile_held_attempt(
    pool: &SqlitePool,
    exec: &dyn StageExecutor,
    job_id: i64,
    attempt: i64,
    kind: &str,
    now_ms: i64,
) -> Result<RunnerOutcome, Error> {
    let outcome = exec.reconcile(job_id, attempt).await;
    sqlx::query(
        "INSERT INTO config_stage_events (job_id, from_state, to_state, detail, at) VALUES (?, 'held', 'held', ?, ?)",
    )
    .bind(job_id)
    .bind(format!("reconciled {kind} attempt={attempt} outcome={outcome:?}"))
    .bind(now_ms)
    .execute(pool)
    .await?;
    Ok(RunnerOutcome::Reconciled)
}

/// Post-write gate: pass advances, pause pauses without rollback, and a
/// hold rolls back only `targets` (the failed stage's AP group) through
/// the executor when a pre-stage snapshot exists.
struct VerifyContext<'a> {
    job_id: i64,
    kind: StageKind,
    targets: &'a [i64],
    snapshot_ref: Option<&'a str>,
    input: GateInput,
    readback_verified: bool,
}

async fn finish_verifying(
    pool: &SqlitePool,
    exec: &dyn StageExecutor,
    config: &GateConfig,
    context: VerifyContext<'_>,
) -> Result<RunnerOutcome, Error> {
    let VerifyContext {
        job_id,
        kind,
        targets,
        snapshot_ref,
        mut input,
        readback_verified,
    } = context;
    input
        .evidence
        .retain(|e| e.kind() != CheckKind::ManagementReadback);
    input.evidence.push(Evidence::ManagementReadback(Stamped {
        source: EvidenceSource::ExecutorReadback,
        observed_at_ms: input.now_ms,
        value: readback_verified,
    }));
    let decision = health::evaluate(config, &input);
    match decision.outcome {
        Outcome::Pass => {
            transition(
                pool,
                job_id,
                decision.target_state(kind),
                "health gate passed",
            )
            .await?;
            Ok(RunnerOutcome::Passed)
        }
        Outcome::Pause => {
            transition(pool, job_id, StageState::Paused, "upstream unavailable").await?;
            Ok(RunnerOutcome::Paused)
        }
        Outcome::Hold => {
            if kind != StageKind::Ap || snapshot_ref.is_none() {
                transition(pool, job_id, StageState::Held, "health gate failed").await?;
                return Ok(RunnerOutcome::Held);
            }
            transition(
                pool,
                job_id,
                StageState::RollbackPending,
                "health gate failed",
            )
            .await?;
            let Some(rb) = exec.rollback(job_id, targets, snapshot_ref).await else {
                transition(pool, job_id, StageState::Held, "executor rejected rollback").await?;
                return Ok(RunnerOutcome::Held);
            };
            persist_attempt(pool, job_id, "rollback_attempt_id", rb.attempt_id()).await?;
            if !rb.verified() {
                transition(
                    pool,
                    job_id,
                    StageState::RollbackVerifying,
                    "rollback read-back required",
                )
                .await?;
                return Ok(RunnerOutcome::Held);
            }
            transition(
                pool,
                job_id,
                StageState::RollbackVerifying,
                "rollback read-back",
            )
            .await?;
            transition(pool, job_id, StageState::Held, "rollback verified").await?;
            Ok(RunnerOutcome::RolledBack)
        }
    }
}

/// Apply one stage. Refuses dispatch unless the persisted state is this
/// stage's pending state (so no next-stage write before the prior gate
/// passes) and the pre-dispatch gate passes through `guarded_dispatch`.
/// `targets` are this stage's targets revalidated by the caller under
/// executor admission.
pub(crate) struct StageRequest<'a> {
    kind: StageKind,
    job_id: i64,
    targets: &'a [i64],
    preflight: GateInput,
    postflight: GateInput,
}

pub(crate) fn stage_request(
    kind: StageKind,
    job_id: i64,
    targets: &[i64],
    preflight: GateInput,
    postflight: GateInput,
) -> StageRequest<'_> {
    StageRequest {
        kind,
        job_id,
        targets,
        preflight,
        postflight,
    }
}

pub(crate) async fn apply_stage(
    pool: &SqlitePool,
    exec: &dyn StageExecutor,
    config: &GateConfig,
    request: StageRequest<'_>,
) -> Result<RunnerOutcome, Error> {
    apply_stage_inner(pool, exec, config, request, None).await
}

async fn apply_stage_authorized(
    pool: &SqlitePool,
    exec: &dyn StageExecutor,
    config: &GateConfig,
    request: StageRequest<'_>,
    lease: &Lease,
    fence: &DispatchFence<'_>,
) -> Result<RunnerOutcome, Error> {
    apply_stage_inner(pool, exec, config, request, Some((lease, fence))).await
}

async fn apply_stage_inner(
    pool: &SqlitePool,
    exec: &dyn StageExecutor,
    config: &GateConfig,
    request: StageRequest<'_>,
    dispatch: Option<(&Lease, &DispatchFence<'_>)>,
) -> Result<RunnerOutcome, Error> {
    let StageRequest {
        kind,
        job_id,
        targets,
        preflight,
        postflight,
    } = request;
    let stage = stages::load(pool, job_id).await?;
    if stage.state != pending(kind) {
        return Err(Error::NotReady);
    }
    let pre = health::evaluate(config, &preflight);
    match pre.outcome {
        Outcome::Pause => {
            transition(pool, job_id, StageState::Paused, "upstream unavailable").await?;
            return Ok(RunnerOutcome::Paused);
        }
        Outcome::Hold => {
            transition(pool, job_id, StageState::Held, "pre-dispatch gate failed").await?;
            return Ok(RunnerOutcome::Held);
        }
        Outcome::Pass => {}
    }
    transition(pool, job_id, applying(kind), "executor apply").await?;
    let outcome = health::guarded_dispatch(&pre, || match dispatch {
        Some((lease, fence)) => exec.apply_authorized(job_id, targets, lease, fence),
        None => exec.apply(job_id, targets),
    })
    .await
    .map_err(|_| Error::GateBlocked)?;
    let Some(outcome) = outcome else {
        transition(pool, job_id, StageState::Held, "executor rejected dispatch").await?;
        return Ok(RunnerOutcome::Held);
    };
    persist_attempt(pool, job_id, "apply_attempt_id", outcome.attempt_id()).await?;
    transition(pool, job_id, verifying(kind), "executor read-back").await?;
    if !outcome.verified() {
        // Uncertain (or known-failed) write: hold, never re-write and
        // never roll back an unknown outcome; reconcile on restart.
        transition(pool, job_id, StageState::Held, "write outcome uncertain").await?;
        return Ok(RunnerOutcome::Held);
    }
    finish_verifying(
        pool,
        exec,
        config,
        VerifyContext {
            job_id,
            kind,
            targets,
            snapshot_ref: stage.snapshot_ref.as_deref(),
            input: postflight,
            readback_verified: true,
        },
    )
    .await
}

/// Restart recovery: reconcile any outstanding executor attempt with a
/// fresh read-back before new work. A held stage stays held (recovery
/// never reopens it); an interrupted applying/verifying/paused stage
/// resumes verification with fresh evidence and writes nothing new.
pub(crate) async fn reconcile_outstanding(
    pool: &SqlitePool,
    exec: &dyn StageExecutor,
    config: &GateConfig,
    job_id: i64,
    targets: &[i64],
    input: GateInput,
) -> Result<RunnerOutcome, Error> {
    let stage = stages::load(pool, job_id).await?;
    let (mut apply_attempt, mut rollback_attempt) = attempts(pool, job_id).await?;
    if stage.state == StageState::RollbackPending && rollback_attempt.is_none() {
        rollback_attempt = exec.outstanding_rollback_attempt(job_id).await;
        if let Some(attempt) = rollback_attempt {
            persist_attempt(pool, job_id, "rollback_attempt_id", attempt).await?;
        }
    }
    if matches!(
        stage.state,
        StageState::RollbackPending | StageState::RollbackVerifying
    ) && let Some(attempt) = rollback_attempt
    {
        let outcome = exec.reconcile(job_id, attempt).await;
        if matches!(outcome, ReconcileOutcome::Verified { .. }) {
            if stage.state == StageState::RollbackPending {
                transition(
                    pool,
                    job_id,
                    StageState::RollbackVerifying,
                    "rollback read-back",
                )
                .await?;
            }
            transition(pool, job_id, StageState::Held, "rollback verified").await?;
            return Ok(RunnerOutcome::RolledBack);
        }
        transition(pool, job_id, StageState::Held, "rollback still unknown").await?;
        return Ok(RunnerOutcome::Held);
    }
    if stage.state == StageState::Held
        && let Some(attempt) = rollback_attempt
    {
        return reconcile_held_attempt(pool, exec, job_id, attempt, "rollback", input.now_ms).await;
    }
    if apply_attempt.is_none()
        && matches!(
            stage.state,
            StageState::ApApplying | StageState::SiteApplying | StageState::FleetApplying
        )
    {
        apply_attempt = exec.outstanding_apply_attempt(job_id).await;
        if let Some(attempt) = apply_attempt {
            persist_attempt(pool, job_id, "apply_attempt_id", attempt).await?;
        }
    }
    let Some(attempt) = apply_attempt else {
        return Err(Error::NotReady);
    };
    if stage.state == StageState::Held {
        return reconcile_held_attempt(pool, exec, job_id, attempt, "apply", input.now_ms).await;
    }
    let outcome = exec.reconcile(job_id, attempt).await;
    let kind = if stage.state == StageState::Paused {
        paused_kind(pool, job_id).await?
    } else {
        kind_of(stage.state)
    };
    let Some(kind) = kind else {
        return Err(Error::NotReady);
    };
    if matches!(outcome, ReconcileOutcome::Verified { .. }) {
        if stage.state == applying(kind) {
            transition(pool, job_id, verifying(kind), "reconciled read-back").await?;
        } else if stage.state == StageState::Paused {
            transition(pool, job_id, verifying(kind), "resumed").await?;
        }
        finish_verifying(
            pool,
            exec,
            config,
            VerifyContext {
                job_id,
                kind,
                targets,
                snapshot_ref: stage.snapshot_ref.as_deref(),
                input,
                readback_verified: true,
            },
        )
        .await
    } else {
        transition(
            pool,
            job_id,
            StageState::Held,
            "reconcile unknown or no effect",
        )
        .await?;
        Ok(RunnerOutcome::Held)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config_jobs::health::{ApprovedSignalMcs, Roster};
    use crate::{
        admission::ClaimWriter,
        auth::standards::drift::{Plan, PlanKey},
        bootstrap::storage::MIGRATIONS,
        config_jobs::worker::Worker as MountedWorker,
    };
    use sqlx::sqlite::{SqliteConnectOptions, SqlitePoolOptions};
    use std::{sync::Mutex, time::Instant};

    const NOW: i64 = 1_000_000;
    const START: i64 = NOW - 60_000;
    type ExecutorCall = (String, Vec<i64>, Option<String>);

    #[derive(Default)]
    struct Fake {
        apply: Mutex<Vec<WriteOutcome>>,
        rollback: Mutex<Vec<WriteOutcome>>,
        reconcile: Mutex<Vec<ReconcileOutcome>>,
        calls: Mutex<Vec<ExecutorCall>>,
        reconciled_attempts: Mutex<Vec<i64>>,
        authorizations: Mutex<Vec<(i64, i64, i64, usize)>>,
    }
    impl Fake {
        fn log(&self, name: &str, targets: &[i64], snap: Option<&str>) {
            self.calls.lock().unwrap().push((
                name.into(),
                targets.to_vec(),
                snap.map(str::to_string),
            ));
        }
        fn calls(&self) -> Vec<ExecutorCall> {
            self.calls.lock().unwrap().clone()
        }
    }
    impl StageExecutor for Fake {
        fn outstanding_apply_attempt(&self, _j: i64) -> BoxFut<'_, Option<i64>> {
            Box::pin(async { Some(107) })
        }
        fn outstanding_rollback_attempt(&self, _j: i64) -> BoxFut<'_, Option<i64>> {
            Box::pin(async { Some(108) })
        }
        fn apply(&self, _j: i64, t: &[i64]) -> BoxFut<'_, Option<WriteOutcome>> {
            self.log("apply", t, None);
            Box::pin(async move { Some(self.apply.lock().unwrap().remove(0)) })
        }
        fn apply_authorized<'a>(
            &'a self,
            job_id: i64,
            targets: &'a [i64],
            lease: &'a Lease,
            fence: &'a DispatchFence<'_>,
        ) -> BoxFut<'a, Option<WriteOutcome>> {
            self.authorizations.lock().unwrap().push((
                job_id,
                lease.job_id(),
                fence.ap_id,
                fence.intent_digest.len(),
            ));
            self.apply(job_id, targets)
        }
        fn rollback(
            &self,
            _j: i64,
            t: &[i64],
            s: Option<&str>,
        ) -> BoxFut<'_, Option<WriteOutcome>> {
            self.log("rollback", t, s);
            Box::pin(async move { Some(self.rollback.lock().unwrap().remove(0)) })
        }
        fn reconcile(&self, _j: i64, a: i64) -> BoxFut<'_, ReconcileOutcome> {
            self.log("reconcile", &[], None);
            self.reconciled_attempts.lock().unwrap().push(a);
            Box::pin(async move { self.reconcile.lock().unwrap().remove(0) })
        }
    }

    struct PassingChecks;
    impl RunWindowChecks for PassingChecks {
        fn current_revision(&self, _job_id: i64) -> BoxFut<'_, bool> {
            Box::pin(async { true })
        }
        fn write_permitted(&self, _lease: &Lease) -> BoxFut<'_, bool> {
            Box::pin(async { true })
        }
    }

    fn plan() -> Plan {
        Plan {
            key: PlanKey {
                device_id: 7,
                field: "ntp".into(),
                revision: 1,
            },
            expected: serde_json::json!("192.0.2.1"),
            assignment_id: 3,
        }
    }

    fn scheduled_window() -> WindowSettings<'static> {
        WindowSettings {
            enabled: true,
            zone: crate::queue::windows::ScheduleZone::Named(jiff::tz::TimeZone::UTC),
            days: &[jiff::civil::Weekday::Monday],
            start_hour: 10,
            end_hour: 13,
            ramp_minutes: &[30, 120],
            ordinal: std::num::NonZeroUsize::MIN,
            stored_cutoff: None,
        }
    }

    #[tokio::test]
    #[expect(
        clippy::too_many_lines,
        reason = "The test follows admission, a deferred claim, dispatch, restart, and recovery"
    )]
    async fn scheduled_runner_waits_for_window_then_recovers_without_reapplying()
    -> Result<(), Box<dyn std::error::Error>> {
        const WINDOW_START: i64 = 1_768_212_000_000;
        let directory = tempfile::tempdir()?;
        let database_path = directory.path().join("manager.db");
        let options = SqliteConnectOptions::new()
            .filename(&database_path)
            .create_if_missing(true);
        let pool = SqlitePoolOptions::new()
            .max_connections(2)
            .connect_with(options)
            .await?;
        MIGRATIONS.run(&pool).await?;
        sqlx::query("INSERT INTO sites (id, name) VALUES (1, 'site')")
            .execute(&pool)
            .await?;
        sqlx::raw_sql(
            "INSERT INTO secret_versions VALUES ('fixture', 1, 'verified', 1, 'fixture');
             INSERT INTO devices (id, ip, site_id, vendor, model, role, secret_id, secret_version)
             VALUES (7, '192.0.2.7', 1, 'tachyon', 'TNA-301', 'ap', 'fixture', 1);",
        )
        .execute(&pool)
        .await?;
        let fake = std::sync::Arc::new(Fake {
            apply: Mutex::new(vec![WriteOutcome::Uncertain { attempt_id: 77 }]),
            reconcile: Mutex::new(vec![ReconcileOutcome::StillUnknown { attempt_id: 77 }]),
            ..Fake::default()
        });
        let worker = MountedWorker::with_test_executor(fake.clone());
        let job = worker
            .admit_safe_plan(&pool, "1", &plan(), WINDOW_START - 1_000)
            .await?;
        let repeated = worker
            .admit_safe_plan(&pool, "1", &plan(), WINDOW_START - 500)
            .await?;
        assert_eq!(job, repeated);
        let monotonic = Instant::now();
        let reading = |utc_ms| ClockReading { utc_ms, monotonic };
        let queue = Queue::new(pool.clone(), ClaimWriter, || reading(WINDOW_START - 1_000)).await?;
        let checks = PassingChecks;
        let unavailable = MountedWorker::production();
        let before = WINDOW_START - 1;
        let before_request =
            LeaseRequest::new("worker-before", reading(before), WINDOW_START + 60_000)?;
        let claim_count_before =
            sqlx::query_scalar::<_, i64>("SELECT count(*) FROM queue_site_leases WHERE job_id = ?")
                .bind(job)
                .fetch_one(&pool)
                .await?;
        assert!(matches!(
            unavailable
                .run_window(
                    &pool,
                    &queue,
                    &checks,
                    &config(),
                    job,
                    "1",
                    &before_request,
                    || reading(before),
                    &scheduled_window(),
                    &[7],
                    input(true),
                    input(true),
                )
                .await,
            Err(crate::config_jobs::worker::Error::MissingExecutor)
        ));
        let claim_count_after =
            sqlx::query_scalar::<_, i64>("SELECT count(*) FROM queue_site_leases WHERE job_id = ?")
                .bind(job)
                .fetch_one(&pool)
                .await?;
        assert_eq!(claim_count_before, claim_count_after);

        let waiting = worker
            .run_window(
                &pool,
                &queue,
                &checks,
                &config(),
                job,
                "1",
                &before_request,
                || reading(before),
                &scheduled_window(),
                &[7],
                input(true),
                input(true),
            )
            .await?;
        assert_eq!(waiting, None);
        assert_eq!(fake.calls().len(), 0);
        assert_eq!(
            sqlx::query_scalar::<_, String>("SELECT state FROM queue_jobs WHERE id = ?")
                .bind(job)
                .fetch_one(&pool)
                .await?,
            "queued"
        );

        let during = WINDOW_START + 60_000;
        let during_request = LeaseRequest::new("worker-during", reading(during), during + 120_000)?;
        let dispatched = worker
            .run_window(
                &pool,
                &queue,
                &checks,
                &config(),
                job,
                "1",
                &during_request,
                || reading(during),
                &scheduled_window(),
                &[7],
                input(true),
                input(true),
            )
            .await?;
        assert_eq!(dispatched, Some(RunnerOutcome::Held));
        assert_eq!(
            fake.calls().iter().filter(|call| call.0 == "apply").count(),
            1
        );
        assert_eq!(
            *fake.authorizations.lock().unwrap(),
            vec![(job, job, 7, 32)]
        );
        sqlx::query("UPDATE queue_jobs SET state = 'uncertain' WHERE id = ?")
            .bind(job)
            .execute(&pool)
            .await?;
        sqlx::query("UPDATE queue_site_leases SET expires_at = ? WHERE job_id = ?")
            .bind(during - 1)
            .bind(job)
            .execute(&pool)
            .await?;
        drop(queue);

        let after_restart = during + 31 * 60_000;
        let recovery_clock = ClockReading {
            utc_ms: after_restart,
            monotonic: Instant::now(),
        };
        let restarted = Queue::new(pool.clone(), ClaimWriter, || recovery_clock).await?;
        let recovery_request =
            LeaseRequest::new("worker-recovery", recovery_clock, after_restart + 120_000)?;
        let recovered = worker
            .run_window(
                &pool,
                &restarted,
                &checks,
                &config(),
                job,
                "1",
                &recovery_request,
                || recovery_clock,
                &scheduled_window(),
                &[7],
                input(true),
                input(true),
            )
            .await?;
        assert_eq!(recovered, Some(RunnerOutcome::Reconciled));
        assert_eq!(stages::load(&pool, job).await?.state, StageState::Held);
        let calls = fake.calls();
        assert_eq!(calls.iter().filter(|call| call.0 == "apply").count(), 1);
        assert_eq!(calls.iter().filter(|call| call.0 == "reconcile").count(), 1);
        drop(restarted);
        pool.close().await;
        Ok(())
    }

    #[tokio::test]
    async fn ready_reconciliation_hands_off_the_site_lease()
    -> Result<(), Box<dyn std::error::Error>> {
        const WINDOW_START: i64 = 1_768_212_000_000;
        let (pool, _directory) = scheduled_db().await?;
        sqlx::query("UPDATE config_job_stages SET state = 'ap_applying', apply_attempt_id = 107 WHERE job_id = 1")
            .execute(&pool).await?;
        let monotonic = Instant::now();
        let reading = ClockReading {
            utc_ms: WINDOW_START + 60_000,
            monotonic,
        };
        let queue = Queue::new(pool.clone(), ClaimWriter, || reading).await?;
        let request = LeaseRequest::new("ready-recovery", reading, reading.utc_ms + 120_000)?;
        let fake = Fake {
            reconcile: Mutex::new(vec![ReconcileOutcome::StillUnknown { attempt_id: 107 }]),
            ..Fake::default()
        };
        run_window(
            &pool,
            &queue,
            &fake,
            &PassingChecks,
            &config(),
            1,
            "1",
            &request,
            || reading,
            &scheduled_window(),
            &[11],
            input(true),
            input(true),
        )
        .await?;
        assert_eq!(
            fake.calls()
                .iter()
                .filter(|call| call.0 == "reconcile")
                .count(),
            1
        );
        assert_eq!(
            sqlx::query_scalar::<_, Option<i64>>(
                "SELECT job_id FROM queue_site_leases WHERE site_id = '1'"
            )
            .fetch_one(&pool)
            .await?,
            None
        );
        Ok(())
    }

    #[tokio::test]
    async fn ready_reconciliation_error_hands_off_the_site_lease()
    -> Result<(), Box<dyn std::error::Error>> {
        const WINDOW_START: i64 = 1_768_212_000_000;
        let (pool, _directory) = scheduled_db().await?;
        sqlx::query("UPDATE config_job_stages SET state = 'ap_applying', apply_attempt_id = 107 WHERE job_id = 1")
            .execute(&pool).await?;
        let monotonic = Instant::now();
        let reading = ClockReading {
            utc_ms: WINDOW_START + 60_000,
            monotonic,
        };
        let queue = Queue::new(pool.clone(), ClaimWriter, || reading).await?;
        let request = LeaseRequest::new("ready-error", reading, reading.utc_ms + 120_000)?;
        sqlx::query("CREATE TRIGGER fail_stage_update BEFORE UPDATE ON config_job_stages BEGIN SELECT RAISE(FAIL, 'injected reconcile error'); END")
            .execute(&pool).await?;
        let fake = Fake {
            reconcile: Mutex::new(vec![ReconcileOutcome::StillUnknown { attempt_id: 107 }]),
            ..Fake::default()
        };
        assert!(
            run_window(
                &pool,
                &queue,
                &fake,
                &PassingChecks,
                &config(),
                1,
                "1",
                &request,
                || reading,
                &scheduled_window(),
                &[11],
                input(true),
                input(true)
            )
            .await
            .is_err()
        );
        assert_eq!(
            sqlx::query_scalar::<_, Option<i64>>(
                "SELECT job_id FROM queue_site_leases WHERE site_id = '1'"
            )
            .fetch_one(&pool)
            .await?,
            None
        );
        Ok(())
    }

    #[tokio::test]
    async fn run_window_does_not_reconcile_when_another_owner_holds_the_site_lease()
    -> Result<(), Box<dyn std::error::Error>> {
        const WINDOW_START: i64 = 1_768_212_000_000;
        let (pool, _directory) = scheduled_db().await?;
        sqlx::query("UPDATE config_job_stages SET state = 'ap_applying', apply_attempt_id = 107 WHERE job_id = 1")
            .execute(&pool).await?;
        let monotonic = Instant::now();
        let reading = ClockReading {
            utc_ms: WINDOW_START + 60_000,
            monotonic,
        };
        let queue = Queue::new(pool.clone(), ClaimWriter, || reading).await?;
        let settings = scheduled_window();
        let held_request = LeaseRequest::new("site-owner", reading, reading.utc_ms + 120_000)?;
        assert!(matches!(
            queue
                .claim_scheduled("1", 1, &held_request, || reading, &settings)
                .await?,
            ScheduledClaim::Ready { .. }
        ));
        let request = LeaseRequest::new("other-worker", reading, reading.utc_ms + 120_000)?;
        let fake = Fake::default();
        assert_eq!(
            run_window(
                &pool,
                &queue,
                &fake,
                &PassingChecks,
                &config(),
                1,
                "1",
                &request,
                || reading,
                &settings,
                &[11],
                input(true),
                input(true)
            )
            .await?,
            None
        );
        assert_eq!(fake.calls().len(), 0);
        Ok(())
    }

    fn config() -> GateConfig {
        GateConfig {
            signal_mcs: Some(ApprovedSignalMcs {
                source_id: "poll-v1".into(),
                min_signal_dbm: -70,
                min_mcs: 5,
            }),
            ..GateConfig::default()
        }
    }
    fn stamped<T>(s: EvidenceSource, at: i64, v: T) -> Stamped<T> {
        Stamped {
            source: s,
            observed_at_ms: at,
            value: v,
        }
    }
    fn input(roster_ok: bool) -> GateInput {
        GateInput {
            now_ms: NOW,
            stage_started_at_ms: START,
            evidence: vec![
                Evidence::Upstream(stamped(EvidenceSource::UpstreamProbe, NOW, true)),
                Evidence::ManagementReadback(stamped(EvidenceSource::ExecutorReadback, NOW, true)),
                Evidence::CpeRoster(stamped(
                    EvidenceSource::RosterObservation,
                    NOW,
                    Roster {
                        expected: vec!["cpe1".into()],
                        returned: if roster_ok {
                            vec!["cpe1".into()]
                        } else {
                            vec![]
                        },
                        completed_at_ms: if roster_ok { Some(START + 1_000) } else { None },
                    },
                )),
                Evidence::SignalMcs(stamped(
                    EvidenceSource::SignalMcs("poll-v1".into()),
                    NOW,
                    crate::config_jobs::health::SignalMcs {
                        signal_dbm: -60,
                        mcs: 9,
                    },
                )),
            ],
        }
    }

    #[tokio::test]
    async fn missing_health_evidence_holds_scheduler_dispatch_without_a_write() {
        let pool = db().await;
        let fake = Fake::default();
        let evidence = GateInput {
            now_ms: NOW,
            stage_started_at_ms: START,
            evidence: Vec::new(),
        };
        let outcome = apply_stage(
            &pool,
            &fake,
            &config(),
            stage_request(StageKind::Ap, 1, &[7], evidence.clone(), evidence),
        )
        .await
        .unwrap();
        assert_eq!(outcome, RunnerOutcome::Paused);
        assert_eq!(fake.calls().len(), 0);
        assert_eq!(state(&pool).await, StageState::Paused);
    }

    async fn db() -> SqlitePool {
        let pool = sqlx::sqlite::SqlitePoolOptions::new()
            .max_connections(1)
            .connect("sqlite::memory:")
            .await
            .unwrap();
        sqlx::migrate!().run(&pool).await.unwrap();
        sqlx::raw_sql("INSERT INTO sites (id, name) VALUES (1, 'test'); INSERT INTO queue_jobs VALUES (1, 'k', '1', 'queued', 1, 1); INSERT INTO config_job_admission (job_id, actor_id, actor, request_id, intent_digest, intent_json, target_ids) VALUES (1, 1, 'test', 'r1', X'01', '{}', '[]');").execute(&pool).await.unwrap();
        stages::create(&pool, 1, "[]", Some("snap-1"))
            .await
            .unwrap();
        pool
    }
    async fn scheduled_db() -> Result<(SqlitePool, tempfile::TempDir), Box<dyn std::error::Error>> {
        let directory = tempfile::tempdir()?;
        let options = SqliteConnectOptions::new()
            .filename(directory.path().join("manager.db"))
            .create_if_missing(true);
        let pool = SqlitePoolOptions::new()
            .max_connections(2)
            .connect_with(options)
            .await?;
        MIGRATIONS.run(&pool).await?;
        sqlx::raw_sql("INSERT INTO sites (id, name) VALUES (1, 'test'); INSERT INTO queue_jobs VALUES (1, 'k', '1', 'queued', 1, 1); INSERT INTO config_job_admission (job_id, actor_id, actor, request_id, intent_digest, intent_json, target_ids) VALUES (1, 1, 'test', 'r1', X'01', '{}', '[]');")
            .execute(&pool).await?;
        stages::create(&pool, 1, "[]", Some("snap-1")).await?;
        Ok((pool, directory))
    }
    async fn state(pool: &SqlitePool) -> StageState {
        stages::load(pool, 1).await.unwrap().state
    }

    #[tokio::test]
    async fn write_and_readback_success_passes_stage_and_persists_attempt() {
        let pool = db().await;
        let fake = Fake {
            apply: Mutex::new(vec![WriteOutcome::Verified { attempt_id: 101 }]),
            ..Fake::default()
        };
        let out = apply_stage(
            &pool,
            &fake,
            &config(),
            StageRequest {
                job_id: 1,
                kind: StageKind::Ap,
                targets: &[11],
                preflight: input(true),
                postflight: input(true),
            },
        )
        .await
        .unwrap();
        assert_eq!(out, RunnerOutcome::Passed);
        assert_eq!(state(&pool).await, StageState::ApPassed);
        assert_eq!(attempts(&pool, 1).await.unwrap(), (Some(101), None));
        assert_eq!(fake.calls(), vec![("apply".into(), vec![11], None)]);
    }

    #[tokio::test]
    async fn uncertain_apply_stays_held_and_reconciles_without_rewrite() {
        let pool = db().await;
        let fake = Fake {
            apply: Mutex::new(vec![WriteOutcome::Uncertain { attempt_id: 102 }]),
            reconcile: Mutex::new(vec![ReconcileOutcome::Verified { attempt_id: 102 }]),
            ..Fake::default()
        };
        let out = apply_stage(
            &pool,
            &fake,
            &config(),
            StageRequest {
                job_id: 1,
                kind: StageKind::Ap,
                targets: &[11],
                preflight: input(true),
                postflight: input(true),
            },
        )
        .await
        .unwrap();
        assert_eq!(out, RunnerOutcome::Held);
        assert_eq!(state(&pool).await, StageState::Held);
        let out = reconcile_outstanding(&pool, &fake, &config(), 1, &[11], input(true))
            .await
            .unwrap();
        assert_eq!(out, RunnerOutcome::Reconciled);
        assert_eq!(state(&pool).await, StageState::Held);
        assert_eq!(attempts(&pool, 1).await.unwrap(), (Some(102), None));
        assert_eq!(fake.calls().iter().filter(|c| c.0 == "apply").count(), 1);
    }

    #[tokio::test]
    async fn restart_recovers_held_uncertain_apply_without_rewrite() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("stages.db");
        let options = sqlx::sqlite::SqliteConnectOptions::new()
            .filename(&path)
            .create_if_missing(true);
        let pool = sqlx::sqlite::SqlitePoolOptions::new()
            .max_connections(1)
            .connect_with(options)
            .await
            .unwrap();
        sqlx::migrate!().run(&pool).await.unwrap();
        sqlx::raw_sql("INSERT INTO sites (id, name) VALUES (1, 'test'); INSERT INTO queue_jobs VALUES (1, 'k', '1', 'queued', 1, 1); INSERT INTO config_job_admission (job_id, actor_id, actor, request_id, intent_digest, intent_json, target_ids) VALUES (1, 1, 'test', 'r1', X'01', '{}', '[]');")
            .execute(&pool).await.unwrap();
        stages::create(&pool, 1, "[]", Some("snap-1"))
            .await
            .unwrap();
        transition(&pool, 1, StageState::ApApplying, "executor apply")
            .await
            .unwrap();
        transition(&pool, 1, StageState::ApVerifying, "executor read-back")
            .await
            .unwrap();
        persist_attempt(&pool, 1, "apply_attempt_id", 109)
            .await
            .unwrap();
        transition(&pool, 1, StageState::Held, "write outcome uncertain")
            .await
            .unwrap();
        pool.close().await;

        let options = sqlx::sqlite::SqliteConnectOptions::new()
            .filename(&path)
            .create_if_missing(false);
        let reopened = sqlx::sqlite::SqlitePoolOptions::new()
            .max_connections(1)
            .connect_with(options)
            .await
            .unwrap();
        let recovery_stages = stages::list_active(&reopened).await.unwrap();
        assert!(
            recovery_stages
                .iter()
                .any(|stage| stage.job_id == 1 && stage.state == StageState::Held)
        );
        let fake = Fake {
            reconcile: Mutex::new(vec![ReconcileOutcome::StillUnknown { attempt_id: 109 }]),
            ..Fake::default()
        };

        let outcome = reconcile_outstanding(&reopened, &fake, &config(), 1, &[11], input(true))
            .await
            .unwrap();

        assert_eq!(outcome, RunnerOutcome::Reconciled);
        assert_eq!(state(&reopened).await, StageState::Held);
        assert_eq!(fake.reconciled_attempts.lock().unwrap().as_slice(), &[109]);
        assert_eq!(
            fake.calls().iter().filter(|call| call.0 == "apply").count(),
            0
        );
    }

    #[tokio::test]
    async fn restart_recovers_held_rollback_attempt_without_new_write() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("stages.db");
        let options = sqlx::sqlite::SqliteConnectOptions::new()
            .filename(&path)
            .create_if_missing(true);
        let pool = sqlx::sqlite::SqlitePoolOptions::new()
            .max_connections(1)
            .connect_with(options)
            .await
            .unwrap();
        sqlx::migrate!().run(&pool).await.unwrap();
        sqlx::raw_sql("INSERT INTO sites (id, name) VALUES (1, 'test'); INSERT INTO queue_jobs VALUES (1, 'k', '1', 'queued', 1, 1); INSERT INTO config_job_admission (job_id, actor_id, actor, request_id, intent_digest, intent_json, target_ids) VALUES (1, 1, 'test', 'r1', X'01', '{}', '[]');")
            .execute(&pool).await.unwrap();
        stages::create(&pool, 1, "[]", Some("snap-1"))
            .await
            .unwrap();
        transition(&pool, 1, StageState::ApApplying, "executor apply")
            .await
            .unwrap();
        transition(&pool, 1, StageState::ApVerifying, "executor read-back")
            .await
            .unwrap();
        persist_attempt(&pool, 1, "apply_attempt_id", 110)
            .await
            .unwrap();
        transition(&pool, 1, StageState::RollbackPending, "executor rollback")
            .await
            .unwrap();
        transition(
            &pool,
            1,
            StageState::RollbackVerifying,
            "rollback outcome uncertain",
        )
        .await
        .unwrap();
        persist_attempt(&pool, 1, "rollback_attempt_id", 111)
            .await
            .unwrap();
        transition(&pool, 1, StageState::Held, "rollback still unknown")
            .await
            .unwrap();
        pool.close().await;

        let options = sqlx::sqlite::SqliteConnectOptions::new()
            .filename(&path)
            .create_if_missing(false);
        let reopened = sqlx::sqlite::SqlitePoolOptions::new()
            .max_connections(1)
            .connect_with(options)
            .await
            .unwrap();
        let recovery_stages = stages::list_active(&reopened).await.unwrap();
        assert!(
            recovery_stages
                .iter()
                .any(|stage| stage.job_id == 1 && stage.state == StageState::Held)
        );
        let fake = Fake {
            reconcile: Mutex::new(vec![ReconcileOutcome::StillUnknown { attempt_id: 111 }]),
            ..Fake::default()
        };

        let outcome = reconcile_outstanding(&reopened, &fake, &config(), 1, &[11], input(true))
            .await
            .unwrap();

        assert_eq!(outcome, RunnerOutcome::Reconciled);
        assert_eq!(state(&reopened).await, StageState::Held);
        assert_eq!(
            attempts(&reopened, 1).await.unwrap(),
            (Some(110), Some(111))
        );
        assert_eq!(fake.reconciled_attempts.lock().unwrap().as_slice(), &[111]);
        assert!(
            fake.calls()
                .iter()
                .all(|call| call.0 != "apply" && call.0 != "rollback")
        );
    }

    #[tokio::test]
    async fn rollback_only_failed_ap_group_with_snapshot() {
        let pool = db().await;
        let fake = Fake {
            apply: Mutex::new(vec![WriteOutcome::Verified { attempt_id: 103 }]),
            rollback: Mutex::new(vec![WriteOutcome::Verified { attempt_id: 104 }]),
            ..Fake::default()
        };
        let out = apply_stage(
            &pool,
            &fake,
            &config(),
            StageRequest {
                job_id: 1,
                kind: StageKind::Ap,
                targets: &[11, 12],
                preflight: input(true),
                postflight: input(false),
            },
        )
        .await
        .unwrap();
        assert_eq!(out, RunnerOutcome::RolledBack);
        assert_eq!(state(&pool).await, StageState::Held);
        assert_eq!(attempts(&pool, 1).await.unwrap(), (Some(103), Some(104)));
        assert_eq!(
            fake.calls()[1],
            ("rollback".into(), vec![11, 12], Some("snap-1".into()))
        );
    }

    #[tokio::test]
    async fn rollback_verification_failure_stays_held() {
        let pool = db().await;
        let fake = Fake {
            apply: Mutex::new(vec![WriteOutcome::Verified { attempt_id: 105 }]),
            rollback: Mutex::new(vec![WriteOutcome::Uncertain { attempt_id: 106 }]),
            ..Fake::default()
        };
        let out = apply_stage(
            &pool,
            &fake,
            &config(),
            StageRequest {
                job_id: 1,
                kind: StageKind::Ap,
                targets: &[11],
                preflight: input(true),
                postflight: input(false),
            },
        )
        .await
        .unwrap();
        assert_eq!(out, RunnerOutcome::Held);
        assert_eq!(state(&pool).await, StageState::RollbackVerifying);
        assert_eq!(attempts(&pool, 1).await.unwrap(), (Some(105), Some(106)));
        assert!(fake.calls().iter().any(|c| c.0 == "rollback"));
    }

    #[tokio::test]
    async fn restart_reconciles_uncertain_rollback_attempt() {
        let pool = db().await;
        transition(&pool, 1, StageState::ApApplying, "apply")
            .await
            .unwrap();
        transition(&pool, 1, StageState::ApVerifying, "verify")
            .await
            .unwrap();
        persist_attempt(&pool, 1, "apply_attempt_id", 105)
            .await
            .unwrap();
        transition(&pool, 1, StageState::RollbackPending, "rollback")
            .await
            .unwrap();
        transition(
            &pool,
            1,
            StageState::RollbackVerifying,
            "uncertain rollback",
        )
        .await
        .unwrap();
        persist_attempt(&pool, 1, "rollback_attempt_id", 106)
            .await
            .unwrap();
        let fake = Fake {
            reconcile: Mutex::new(vec![ReconcileOutcome::Verified { attempt_id: 106 }]),
            ..Fake::default()
        };
        let out = reconcile_outstanding(&pool, &fake, &config(), 1, &[11], input(true))
            .await
            .unwrap();
        assert_eq!(out, RunnerOutcome::RolledBack);
        assert_eq!(fake.reconciled_attempts.lock().unwrap().as_slice(), &[106]);
    }

    #[tokio::test]
    async fn restart_finds_rollback_dispatched_before_attempt_id_was_saved() {
        let pool = db().await;
        transition(&pool, 1, StageState::ApApplying, "apply")
            .await
            .unwrap();
        transition(&pool, 1, StageState::ApVerifying, "verify")
            .await
            .unwrap();
        persist_attempt(&pool, 1, "apply_attempt_id", 105)
            .await
            .unwrap();
        transition(&pool, 1, StageState::RollbackPending, "rollback dispatched")
            .await
            .unwrap();
        let fake = Fake {
            reconcile: Mutex::new(vec![ReconcileOutcome::Verified { attempt_id: 108 }]),
            ..Fake::default()
        };

        let out = reconcile_outstanding(&pool, &fake, &config(), 1, &[11], input(true))
            .await
            .unwrap();

        assert_eq!(out, RunnerOutcome::RolledBack);
        assert_eq!(attempts(&pool, 1).await.unwrap(), (Some(105), Some(108)));
        assert_eq!(fake.reconciled_attempts.lock().unwrap().as_slice(), &[108]);
    }

    #[tokio::test]
    async fn restart_reconciles_outstanding_attempt_without_new_write() {
        let pool = db().await;
        // Simulate a crash after dispatch, before the stage stores the attempt ID.
        transition(&pool, 1, StageState::ApApplying, "crash")
            .await
            .unwrap();
        let fake = Fake {
            reconcile: Mutex::new(vec![ReconcileOutcome::Verified { attempt_id: 107 }]),
            ..Fake::default()
        };
        let out = reconcile_outstanding(&pool, &fake, &config(), 1, &[11], input(true))
            .await
            .unwrap();
        assert_eq!(out, RunnerOutcome::Passed);
        assert_eq!(state(&pool).await, StageState::ApPassed);
        assert_eq!(attempts(&pool, 1).await.unwrap(), (Some(107), None));
        assert_eq!(fake.reconciled_attempts.lock().unwrap().as_slice(), &[107]);
        assert_eq!(fake.calls(), vec![("reconcile".into(), vec![], None)]);
    }

    #[tokio::test]
    async fn no_next_stage_write_before_prior_gate_passes() {
        let pool = db().await;
        let fake = Fake::default();
        // Still ap_pending: a site write must be refused with no dispatch.
        let err = apply_stage(
            &pool,
            &fake,
            &config(),
            StageRequest {
                job_id: 1,
                kind: StageKind::Site,
                targets: &[21],
                preflight: input(true),
                postflight: input(true),
            },
        )
        .await;
        assert!(matches!(err, Err(Error::NotReady)));
        assert_eq!(fake.calls(), Vec::<ExecutorCall>::new());
        assert_eq!(state(&pool).await, StageState::ApPending);
    }

    #[tokio::test]
    async fn upstream_pause_dispatches_nothing() {
        let pool = db().await;
        let fake = Fake::default();
        let mut inp = input(true);
        inp.evidence[0] = Evidence::Upstream(stamped(EvidenceSource::UpstreamProbe, NOW, false));
        let out = apply_stage(
            &pool,
            &fake,
            &config(),
            StageRequest {
                job_id: 1,
                kind: StageKind::Ap,
                targets: &[11],
                preflight: inp.clone(),
                postflight: inp,
            },
        )
        .await
        .unwrap();
        assert_eq!(out, RunnerOutcome::Paused);
        assert_eq!(state(&pool).await, StageState::Paused);
        assert_eq!(fake.calls(), Vec::<ExecutorCall>::new());
    }
}
