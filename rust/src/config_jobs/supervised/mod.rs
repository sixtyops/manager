// used by B8f supervised link-risk jobs
#![cfg_attr(not(test), allow(dead_code))]

//! Fail-closed supervision for jobs that can break the CPE link.
//! Every device write goes through the staged job runner's executor seam
//! ([`StageExecutor`]); this module never calls a device API. Post-write
//! device-path checks and pre-retry re-reads go through [`PathProbe`], and
//! the local-recovery watchdog through [`Watchdog`]. Missing, stale, or
//! unverified evidence or capability holds with zero writes.

use std::future::Future;
use std::pin::Pin;

use crate::config_jobs::runner::{ReconcileOutcome, StageExecutor, WriteOutcome};

pub(crate) type BoxFut<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

/// One ordered stage: `label` is approval/probe identity, `targets` are the
/// executor target ids, `snapshot_ref` is the pre-stage snapshot for rollback.
#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct SupervisedStep {
    pub(crate) label: String,
    pub(crate) targets: Vec<i64>,
    pub(crate) snapshot_ref: Option<String>,
}

/// Operator approval for exactly one stage. Blank actor or a future
/// timestamp never counts as approval.
#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct Approval {
    pub(crate) step: String,
    pub(crate) by: String,
    pub(crate) at_ms: i64,
}

/// How the upstream-port step is performed: an approved integration id or a
/// recorded operator step. Anything else is unverified and holds.
#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) enum UpstreamEvidence {
    ApprovedIntegration(String),
    OperatorStep { by: String, at_ms: i64 },
}

impl UpstreamEvidence {
    fn valid(&self, now_ms: i64, max_age_ms: i64) -> bool {
        match self {
            Self::ApprovedIntegration(id) => !id.trim().is_empty(),
            Self::OperatorStep { by, at_ms } => {
                !by.trim().is_empty() && fresh(*at_ms, now_ms, max_age_ms)
            }
        }
    }
}

/// Named local recovery plus watchdog and timed auto-revert proof, stamped
/// when observed. Stale or unproven evidence holds before any write.
#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct RecoveryEvidence {
    pub(crate) local_recovery: String,
    pub(crate) watchdog_proven: bool,
    pub(crate) revert_after_ms: i64,
    pub(crate) observed_at_ms: i64,
    pub(crate) bench: Vec<BenchEvidence>,
    pub(crate) upstream: UpstreamEvidence,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct BenchEvidence {
    pub(crate) model: String,
    pub(crate) firmware: String,
    pub(crate) target_ids: Vec<i64>,
    pub(crate) passed: bool,
    pub(crate) observed_at_ms: i64,
}

fn fresh(at_ms: i64, now_ms: i64, max_age_ms: i64) -> bool {
    at_ms <= now_ms && now_ms.saturating_sub(at_ms) <= max_age_ms
}

/// Device-path probe behind the executor: `check` verifies the path after a
/// write; `current` re-reads identity and current VLAN/port state (a
/// fingerprint string) before a write or retry. `None` holds.
pub(crate) trait PathProbe: Send + Sync {
    fn check(&self, step: &str, targets: &[i64]) -> BoxFut<'_, bool>;
    fn current(&self, step: &str, targets: &[i64]) -> BoxFut<'_, Option<String>>;
}

/// Arms the device-side watchdog with the timed auto-revert. Returns true
/// only when arming is proven; expiry alone never proves a revert.
pub(crate) trait Watchdog: Send + Sync {
    fn arm(&self, job_id: i64, revert_after_ms: i64, local_recovery: &str) -> BoxFut<'_, bool>;
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum State {
    Preview,
    DryRun,
    WatchdogArmed,
    Writing,
    Held,
    Reverting,
    Reverted,
    RecoveryPending,
    Complete,
}

/// Wire-shaped event, e.g. `{"type":"stage_held","reason":"recovery_unverified"}`.
#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct Event {
    pub(crate) ty: &'static str,
    pub(crate) reason: &'static str,
    pub(crate) step: Option<String>,
}

impl Event {
    fn held(reason: &'static str, step: Option<&str>) -> Self {
        Self {
            ty: "stage_held",
            reason,
            step: step.map(str::to_string),
        }
    }
    pub(crate) fn to_json(&self) -> serde_json::Value {
        let mut map = serde_json::Map::new();
        map.insert("type".into(), self.ty.into());
        map.insert("reason".into(), self.reason.into());
        if let Some(step) = &self.step {
            map.insert("step".into(), step.clone().into());
        }
        serde_json::Value::Object(map)
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct Report {
    pub(crate) state: State,
    pub(crate) events: Vec<Event>,
    pub(crate) applied: Vec<String>,
    pub(crate) reverted: Vec<String>,
}

impl Report {
    fn held(reason: &'static str, step: Option<&str>) -> Self {
        Self {
            state: State::Held,
            events: vec![Event::held(reason, step)],
            applied: vec![],
            reverted: vec![],
        }
    }
    fn held_with(mut self, reason: &'static str, step: Option<&str>) -> Self {
        self.state = State::Held;
        self.events.push(Event::held(reason, step));
        self
    }
}

/// Preflight, with zero writes on failure: one approval per stage, then named
/// local recovery with proven watchdog, a positive timed auto-revert, fresh
/// evidence, and an approved/recorded upstream step.
fn preflight(
    steps: &[SupervisedStep],
    approvals: &[Approval],
    recovery: &RecoveryEvidence,
    now_ms: i64,
    max_age_ms: i64,
) -> Option<(&'static str, Option<String>)> {
    if steps.is_empty() {
        return Some(("empty_plan", None));
    }
    for step in steps {
        let ok = approvals.iter().any(|a| {
            a.step == step.label && !a.by.trim().is_empty() && fresh(a.at_ms, now_ms, max_age_ms)
        });
        if !ok {
            return Some(("approval_missing", Some(step.label.clone())));
        }
    }
    let recovery_ok = !recovery.local_recovery.trim().is_empty()
        && recovery.watchdog_proven
        && recovery.revert_after_ms > 0
        && fresh(recovery.observed_at_ms, now_ms, max_age_ms);
    if !recovery_ok {
        return Some(("recovery_unverified", None));
    }
    let bench_ok = steps.iter().all(|step| {
        step.targets.iter().all(|target| {
            recovery.bench.iter().any(|bench| {
                bench.target_ids.contains(target)
                    && !bench.model.trim().is_empty()
                    && !bench.firmware.trim().is_empty()
                    && bench.passed
                    && fresh(bench.observed_at_ms, now_ms, max_age_ms)
            })
        })
    });
    if !bench_ok {
        return Some(("bench_unverified", None));
    }
    if !recovery.upstream.valid(now_ms, max_age_ms) {
        return Some(("upstream_unverified", None));
    }
    None
}

/// True only when a fresh re-read shows the expected identity/current state.
/// Callers must pass before any (re)try write; missing or mismatched holds.
pub(crate) async fn ready_to_retry(
    probe: &dyn PathProbe,
    step: &SupervisedStep,
    expected_current: &str,
) -> bool {
    probe.current(&step.label, &step.targets).await.as_deref() == Some(expected_current)
}

/// Ordered revert in exact reverse of `attempted` (already in revert order).
/// Verified only when executor rollback verifies *and* the path probe passes;
/// a timer expiry alone never reaches `Reverted`.
async fn revert(
    exec: &dyn StageExecutor,
    probe: &dyn PathProbe,
    job_id: i64,
    attempted: &[SupervisedStep],
    report: &mut Report,
) -> bool {
    report.state = State::Reverting;
    for step in attempted {
        let rb = exec
            .rollback(job_id, &step.targets, step.snapshot_ref.as_deref())
            .await;
        if !rb.is_some_and(WriteOutcome::verified) || !probe.check(&step.label, &step.targets).await
        {
            report.state = State::RecoveryPending;
            report.events.push(Event {
                ty: "recovery_pending",
                reason: "revert_unverified",
                step: Some(step.label.clone()),
            });
            return false;
        }
        report.reverted.push(step.label.clone());
    }
    report.state = State::Reverted;
    true
}

/// Run the supervised sequence. Dry run reports after preflight with zero
/// writes. On loss, completed (plus a known-failed attempted) steps revert
/// in reverse order; concurrent state is re-read before each write.
#[allow(clippy::too_many_arguments)]
#[expect(
    clippy::too_many_lines,
    reason = "Keep guarded step execution and recovery decisions in one ordered path"
)]
pub(crate) async fn run(
    exec: &dyn StageExecutor,
    probe: &dyn PathProbe,
    watchdog: &dyn Watchdog,
    job_id: i64,
    steps: &[SupervisedStep],
    approvals: &[Approval],
    recovery: &RecoveryEvidence,
    now_ms: i64,
    max_age_ms: i64,
    dry_run: bool,
    expected_current: &[(&str, &str)],
) -> Report {
    if let Some((reason, step)) = preflight(steps, approvals, recovery, now_ms, max_age_ms) {
        return Report::held(reason, step.as_deref());
    }
    let mut report = Report {
        state: State::Preview,
        events: vec![],
        applied: vec![],
        reverted: vec![],
    };
    if dry_run {
        report.state = State::DryRun;
        return report;
    }
    if !watchdog
        .arm(job_id, recovery.revert_after_ms, &recovery.local_recovery)
        .await
    {
        return report.held_with("watchdog_unproven", None);
    }
    report.state = State::WatchdogArmed;
    report.events.push(Event {
        ty: "watchdog_armed",
        reason: "watchdog_proven",
        step: None,
    });
    let mut done: Vec<SupervisedStep> = vec![];
    for step in steps {
        report.state = State::Writing;
        let expected = expected_current
            .iter()
            .find(|(label, _)| *label == step.label)
            .map(|(_, want)| *want);
        let reread_ok = match expected {
            Some(want) => ready_to_retry(probe, step, want).await,
            None => false,
        };
        if !reread_ok {
            let order: Vec<SupervisedStep> = done.iter().rev().cloned().collect();
            revert(exec, probe, job_id, &order, &mut report).await;
            if report.state != State::RecoveryPending {
                report.state = State::Held;
            }
            report
                .events
                .push(Event::held("state_unverified", Some(&step.label)));
            return report;
        }
        if !probe.check(&step.label, &step.targets).await {
            let order: Vec<SupervisedStep> = done.iter().rev().cloned().collect();
            revert(exec, probe, job_id, &order, &mut report).await;
            if report.state != State::RecoveryPending {
                report.state = State::Held;
            }
            report
                .events
                .push(Event::held("management_path_down", Some(&step.label)));
            return report;
        }
        let Some(outcome) = exec.apply(job_id, &step.targets).await else {
            report.state = State::Held;
            report
                .events
                .push(Event::held("executor_rejected_dispatch", Some(&step.label)));
            return report;
        };
        match outcome {
            WriteOutcome::Verified { .. } => {}
            WriteOutcome::Uncertain { attempt_id } => {
                // Reconcile first; never blindly re-write an unknown outcome.
                let reconciled = matches!(
                    exec.reconcile(job_id, attempt_id).await,
                    ReconcileOutcome::Verified { .. }
                );
                if !reconciled {
                    let order: Vec<SupervisedStep> = done.iter().rev().cloned().collect();
                    revert(exec, probe, job_id, &order, &mut report).await;
                    report.state = State::RecoveryPending;
                    return report;
                }
            }
            WriteOutcome::Failed { .. } => {
                let mut order = vec![step.clone()];
                order.extend(done.iter().rev().cloned());
                revert(exec, probe, job_id, &order, &mut report).await;
                report.state = if report.reverted.len() == order.len() {
                    State::Reverted
                } else {
                    State::RecoveryPending
                };
                return report;
            }
        }
        if !probe.check(&step.label, &step.targets).await {
            let mut order = vec![step.clone()];
            order.extend(done.iter().rev().cloned());
            revert(exec, probe, job_id, &order, &mut report).await;
            if report.state == State::Reverted {
                report.state = State::Reverted;
            }
            return report;
        }
        report.applied.push(step.label.clone());
        done.push(step.clone());
    }
    report.state = State::Complete;
    report
}
