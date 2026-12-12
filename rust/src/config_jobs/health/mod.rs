// Link-health evidence remains unavailable for config jobs. The worker uses
// the readback check; the broader staged rollout gate remains fail-closed.
#![cfg_attr(not(test), allow(dead_code))]

//! Typed stage health evidence and the pass / hold / pause gate.
//! The gate fails closed: without an approved signal/MCS contract that
//! check is Unknown and the stage holds, and missing upstream evidence
//! pauses the stage with no apply or rollback write.

use std::future::Future;

use crate::config_jobs::stages::StageState;

/// A CPE roster must return within this long after a stage starts.
pub(crate) const CPE_ROSTER_WINDOW_MS: i64 = 300_000;
pub(crate) const DEFAULT_MAX_EVIDENCE_AGE_MS: i64 = 60_000;

#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) enum EvidenceSource {
    ExecutorReadback,
    RosterObservation,
    UpstreamProbe,
    /// Only an approved identifier in [`ApprovedSignalMcs`] is trusted.
    SignalMcs(String),
}

impl EvidenceSource {
    fn signal_mcs_id(&self) -> Option<&str> {
        match self {
            Self::SignalMcs(id) => Some(id),
            _ => None,
        }
    }
}

/// Evidence value plus where it came from and when it was observed.
#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct Stamped<T> {
    pub(crate) source: EvidenceSource,
    pub(crate) observed_at_ms: i64,
    pub(crate) value: T,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct Roster {
    pub(crate) expected: Vec<String>,
    pub(crate) returned: Vec<String>,
    /// When the full expected roster was first seen returned, if ever.
    pub(crate) completed_at_ms: Option<i64>,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) struct SignalMcs {
    pub(crate) signal_dbm: i32,
    pub(crate) mcs: u8,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum CheckKind {
    Upstream,
    ManagementReadback,
    CpeRoster,
    SignalMcs,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) enum Evidence {
    /// Executor tachyon read-back verified the full AP configuration.
    ManagementReadback(Stamped<bool>),
    CpeRoster(Stamped<Roster>),
    SignalMcs(Stamped<SignalMcs>),
    Upstream(Stamped<bool>),
}

impl Evidence {
    pub(crate) fn observed_at_ms(&self) -> i64 {
        match self {
            Self::CpeRoster(e) => e.observed_at_ms,
            Self::SignalMcs(e) => e.observed_at_ms,
            Self::ManagementReadback(e) | Self::Upstream(e) => e.observed_at_ms,
        }
    }
    pub(crate) const fn kind(&self) -> CheckKind {
        match self {
            Self::ManagementReadback(_) => CheckKind::ManagementReadback,
            Self::CpeRoster(_) => CheckKind::CpeRoster,
            Self::SignalMcs(_) => CheckKind::SignalMcs,
            Self::Upstream(_) => CheckKind::Upstream,
        }
    }
}

/// An approved signal/MCS source and thresholds. Its presence is the
/// approval; without it the signal/MCS check stays Unknown.
#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct ApprovedSignalMcs {
    pub(crate) source_id: String,
    pub(crate) min_signal_dbm: i32,
    pub(crate) min_mcs: u8,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct GateConfig {
    pub(crate) max_evidence_age_ms: i64,
    pub(crate) signal_mcs: Option<ApprovedSignalMcs>,
    pub(crate) require_link_health: bool,
}

impl Default for GateConfig {
    fn default() -> Self {
        Self {
            max_evidence_age_ms: DEFAULT_MAX_EVIDENCE_AGE_MS,
            // Fail closed until a signal/MCS source and threshold are approved.
            signal_mcs: None,
            require_link_health: true,
        }
    }
}

impl GateConfig {
    /// Safe configuration fields do not change link operation. Their dispatch
    /// still requires current approval and a write permit; completion requires
    /// the executor's full post-apply read-back.
    pub(crate) fn config_compliance() -> Self {
        Self {
            require_link_health: false,
            ..Self::default()
        }
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct GateInput {
    pub(crate) now_ms: i64,
    pub(crate) stage_started_at_ms: i64,
    pub(crate) evidence: Vec<Evidence>,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum Verdict {
    Pass,
    Fail,
    Unknown,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct CheckResult {
    pub(crate) kind: CheckKind,
    pub(crate) verdict: Verdict,
    pub(crate) detail: &'static str,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum Outcome {
    Pass,
    Hold,
    Pause,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum StageKind {
    Ap,
    Site,
    Fleet,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct GateDecision {
    pub(crate) outcome: Outcome,
    /// Checks in evaluation order, stopping at the first non-pass check.
    pub(crate) checks: Vec<CheckResult>,
}

impl GateDecision {
    pub(crate) const fn allows_dispatch(&self) -> bool {
        matches!(self.outcome, Outcome::Pass)
    }
    pub(crate) const fn target_state(&self, stage: StageKind) -> StageState {
        match self.outcome {
            Outcome::Hold => StageState::Held,
            Outcome::Pause => StageState::Paused,
            Outcome::Pass => match stage {
                StageKind::Ap => StageState::ApPassed,
                StageKind::Site => StageState::SitePassed,
                StageKind::Fleet => StageState::Complete,
            },
        }
    }
}

#[derive(Debug, thiserror::Error)]
pub(crate) enum DispatchError {
    #[error("Executor dispatch is not allowed when the gate outcome is {0:?}.")]
    NotPassed(Outcome),
}

/// Run `dispatch` only on a passed gate, so held or paused stages never
/// reach the executor. Part 3 writes must go through this guard.
pub(crate) async fn guarded_dispatch<F, Fut, R>(
    decision: &GateDecision,
    dispatch: F,
) -> Result<R, DispatchError>
where
    F: FnOnce() -> Fut,
    Fut: Future<Output = R>,
{
    if !decision.allows_dispatch() {
        return Err(DispatchError::NotPassed(decision.outcome));
    }
    Ok(dispatch().await)
}

fn result(kind: CheckKind, verdict: Verdict, detail: &'static str) -> CheckResult {
    CheckResult {
        kind,
        verdict,
        detail,
    }
}

fn stale_detail(now_ms: i64, observed_at_ms: i64, max_age_ms: i64) -> Option<&'static str> {
    if observed_at_ms > now_ms {
        Some("evidence timestamp is in the future")
    } else if now_ms.saturating_sub(observed_at_ms) > max_age_ms {
        Some("evidence is stale")
    } else {
        None
    }
}

fn latest(evidence: &[Evidence], kind: CheckKind) -> Option<&Evidence> {
    evidence
        .iter()
        .filter(|e| e.kind() == kind)
        .max_by_key(|e| e.observed_at_ms())
}

fn upstream_check(config: &GateConfig, input: &GateInput) -> CheckResult {
    let kind = CheckKind::Upstream;
    let Some(Evidence::Upstream(e)) = latest(&input.evidence, kind) else {
        return result(kind, Verdict::Unknown, "upstream evidence is missing");
    };
    if e.source != EvidenceSource::UpstreamProbe {
        return result(
            kind,
            Verdict::Unknown,
            "upstream evidence source does not match",
        );
    }
    if let Some(detail) = stale_detail(input.now_ms, e.observed_at_ms, config.max_evidence_age_ms) {
        return result(kind, Verdict::Unknown, detail);
    }
    if e.value {
        result(kind, Verdict::Pass, "upstream is available")
    } else {
        result(kind, Verdict::Fail, "upstream is unavailable")
    }
}

fn readback_check(config: &GateConfig, input: &GateInput) -> CheckResult {
    let kind = CheckKind::ManagementReadback;
    let Some(Evidence::ManagementReadback(e)) = latest(&input.evidence, kind) else {
        return result(kind, Verdict::Unknown, "read-back evidence is missing");
    };
    if e.source != EvidenceSource::ExecutorReadback {
        return result(
            kind,
            Verdict::Unknown,
            "read-back evidence source does not match",
        );
    }
    if let Some(detail) = stale_detail(input.now_ms, e.observed_at_ms, config.max_evidence_age_ms) {
        return result(kind, Verdict::Unknown, detail);
    }
    if e.value {
        result(kind, Verdict::Pass, "read-back verified")
    } else {
        result(kind, Verdict::Fail, "read-back did not verify")
    }
}

fn roster_check(config: &GateConfig, input: &GateInput) -> CheckResult {
    let kind = CheckKind::CpeRoster;
    let Some(Evidence::CpeRoster(e)) = latest(&input.evidence, kind) else {
        return result(kind, Verdict::Unknown, "roster evidence is missing");
    };
    if e.source != EvidenceSource::RosterObservation {
        return result(
            kind,
            Verdict::Unknown,
            "roster evidence source does not match",
        );
    }
    if let Some(detail) = stale_detail(input.now_ms, e.observed_at_ms, config.max_evidence_age_ms) {
        return result(kind, Verdict::Unknown, detail);
    }
    if e.observed_at_ms < input.stage_started_at_ms {
        return result(
            kind,
            Verdict::Unknown,
            "roster evidence predates stage start",
        );
    }
    let r = &e.value;
    let complete = r.expected.iter().all(|id| r.returned.contains(id));
    let deadline = input
        .stage_started_at_ms
        .saturating_add(CPE_ROSTER_WINDOW_MS);
    match r.completed_at_ms {
        Some(at) if at > deadline => result(kind, Verdict::Fail, "roster returned late"),
        Some(_) if complete => result(kind, Verdict::Pass, "roster returned within window"),
        Some(_) => result(kind, Verdict::Fail, "roster is incomplete"),
        None if input.now_ms > deadline => {
            result(kind, Verdict::Fail, "roster is late and incomplete")
        }
        None => result(kind, Verdict::Unknown, "roster has not fully returned"),
    }
}

fn signal_mcs_check(config: &GateConfig, input: &GateInput) -> CheckResult {
    let kind = CheckKind::SignalMcs;
    let Some(approved) = &config.signal_mcs else {
        return result(kind, Verdict::Unknown, "signal/MCS source is not approved");
    };
    let Some(Evidence::SignalMcs(e)) = latest(&input.evidence, kind) else {
        return result(kind, Verdict::Unknown, "signal/MCS evidence is missing");
    };
    if e.source.signal_mcs_id() != Some(approved.source_id.as_str()) {
        return result(kind, Verdict::Unknown, "signal/MCS source is not approved");
    }
    if let Some(detail) = stale_detail(input.now_ms, e.observed_at_ms, config.max_evidence_age_ms) {
        return result(kind, Verdict::Unknown, detail);
    }
    let v = e.value;
    if v.signal_dbm >= approved.min_signal_dbm && v.mcs >= approved.min_mcs {
        result(kind, Verdict::Pass, "signal/MCS meets threshold")
    } else {
        result(kind, Verdict::Fail, "signal/MCS is below threshold")
    }
}

/// Upstream first (pause), then stage checks in order, holding on the
/// first failed or unknown check.
pub(crate) fn evaluate(config: &GateConfig, input: &GateInput) -> GateDecision {
    if !config.require_link_health {
        if latest(&input.evidence, CheckKind::ManagementReadback).is_none() {
            return GateDecision {
                outcome: Outcome::Pass,
                checks: Vec::new(),
            };
        }
        let check = readback_check(config, input);
        let outcome = match check.verdict {
            Verdict::Pass => Outcome::Pass,
            Verdict::Fail | Verdict::Unknown => Outcome::Hold,
        };
        return GateDecision {
            outcome,
            checks: vec![check],
        };
    }
    let upstream = upstream_check(config, input);
    if upstream.verdict != Verdict::Pass {
        return GateDecision {
            outcome: Outcome::Pause,
            checks: vec![upstream],
        };
    }
    let mut checks = vec![upstream];
    for check_fn in [readback_check, roster_check, signal_mcs_check] {
        let check = check_fn(config, input);
        let passed = check.verdict == Verdict::Pass;
        checks.push(check);
        if !passed {
            return GateDecision {
                outcome: Outcome::Hold,
                checks,
            };
        }
    }
    GateDecision {
        outcome: Outcome::Pass,
        checks,
    }
}

#[cfg(test)]
mod tests {
    use std::cell::Cell;

    use super::*;

    const NOW: i64 = 1_000_000;
    const START: i64 = NOW - 60_000;

    fn stamped<T>(source: EvidenceSource, observed_at_ms: i64, value: T) -> Stamped<T> {
        Stamped {
            source,
            observed_at_ms,
            value,
        }
    }
    fn upstream(at: i64, available: bool) -> Evidence {
        Evidence::Upstream(stamped(EvidenceSource::UpstreamProbe, at, available))
    }
    fn readback(at: i64, verified: bool) -> Evidence {
        Evidence::ManagementReadback(stamped(EvidenceSource::ExecutorReadback, at, verified))
    }
    fn roster(at: i64, completed_at_ms: Option<i64>) -> Evidence {
        Evidence::CpeRoster(stamped(
            EvidenceSource::RosterObservation,
            at,
            Roster {
                expected: vec!["cpe1".into(), "cpe2".into()],
                returned: vec!["cpe1".into(), "cpe2".into()],
                completed_at_ms,
            },
        ))
    }
    fn signal(at: i64, dbm: i32, mcs: u8) -> Evidence {
        Evidence::SignalMcs(stamped(
            EvidenceSource::SignalMcs("poll-v1".into()),
            at,
            SignalMcs {
                signal_dbm: dbm,
                mcs,
            },
        ))
    }
    fn approved() -> GateConfig {
        GateConfig {
            signal_mcs: Some(ApprovedSignalMcs {
                source_id: "poll-v1".into(),
                min_signal_dbm: -70,
                min_mcs: 5,
            }),
            ..GateConfig::default()
        }
    }
    fn input(evidence: Vec<Evidence>) -> GateInput {
        GateInput {
            now_ms: NOW,
            stage_started_at_ms: START,
            evidence,
        }
    }
    fn passing() -> Vec<Evidence> {
        vec![
            upstream(NOW, true),
            readback(NOW, true),
            roster(NOW, Some(START + 1_000)),
            signal(NOW, -60, 9),
        ]
    }

    #[test]
    fn pass_requires_all_checks() {
        let d = evaluate(&approved(), &input(passing()));
        assert_eq!(d.outcome, Outcome::Pass);
        assert_eq!(d.checks.len(), 4);
        assert!(d.allows_dispatch());
        assert_eq!(d.target_state(StageKind::Ap), StageState::ApPassed);
        assert_eq!(d.target_state(StageKind::Fleet), StageState::Complete);
    }

    #[test]
    fn mismatched_upstream_source_pauses() {
        let mut ev = passing();
        ev[0] = Evidence::Upstream(stamped(EvidenceSource::ExecutorReadback, NOW, true));
        let d = evaluate(&approved(), &input(ev));
        assert_eq!(d.outcome, Outcome::Pause);
        assert_eq!(d.checks[0].verdict, Verdict::Unknown);
    }

    #[test]
    fn mismatched_readback_source_holds() {
        let mut ev = passing();
        ev[1] = Evidence::ManagementReadback(stamped(EvidenceSource::UpstreamProbe, NOW, true));
        let d = evaluate(&approved(), &input(ev));
        assert_eq!(d.outcome, Outcome::Hold);
        assert_eq!(d.checks[1].verdict, Verdict::Unknown);
    }

    #[test]
    fn mismatched_roster_source_holds() {
        let mut ev = passing();
        ev[2] = Evidence::CpeRoster(stamped(
            EvidenceSource::ExecutorReadback,
            NOW,
            Roster {
                expected: vec!["cpe1".into(), "cpe2".into()],
                returned: vec!["cpe1".into(), "cpe2".into()],
                completed_at_ms: Some(START + 1_000),
            },
        ));
        let d = evaluate(&approved(), &input(ev));
        assert_eq!(d.outcome, Outcome::Hold);
        assert_eq!(d.checks[2].verdict, Verdict::Unknown);
    }

    #[test]
    fn unapproved_signal_mcs_is_unknown_and_holds() {
        // Default config: no approved source/threshold on main.
        let d = evaluate(&GateConfig::default(), &input(passing()));
        assert_eq!(d.outcome, Outcome::Hold);
        let last = d.checks.last().unwrap();
        assert_eq!(last.kind, CheckKind::SignalMcs);
        assert_eq!(last.verdict, Verdict::Unknown);
        assert_eq!(d.target_state(StageKind::Site), StageState::Held);
    }

    #[test]
    fn first_failure_holds_and_stops_evaluation() {
        // Read-back fails and roster is also bad; roster must not be evaluated.
        let mut ev = passing();
        ev[1] = readback(NOW, false);
        ev[2] = roster(NOW, None);
        let d = evaluate(&approved(), &input(ev));
        assert_eq!(d.outcome, Outcome::Hold);
        assert_eq!(d.checks.len(), 2);
        assert_eq!(d.checks[1].kind, CheckKind::ManagementReadback);
        assert_eq!(d.checks[1].verdict, Verdict::Fail);
    }

    #[test]
    fn missing_and_stale_signal_mcs_hold() {
        let mut ev = passing();
        ev.retain(|e| e.kind() != CheckKind::SignalMcs);
        let d = evaluate(&approved(), &input(ev));
        assert_eq!(d.outcome, Outcome::Hold);
        assert_eq!(d.checks.last().unwrap().verdict, Verdict::Unknown);

        let mut ev = passing();
        ev[3] = signal(NOW - DEFAULT_MAX_EVIDENCE_AGE_MS - 1, -60, 9);
        let d = evaluate(&approved(), &input(ev));
        assert_eq!(d.outcome, Outcome::Hold);
        assert_eq!(d.checks.last().unwrap().detail, "evidence is stale");
    }

    #[test]
    fn signal_mcs_below_threshold_fails() {
        let mut ev = passing();
        ev[3] = signal(NOW, -80, 9);
        let d = evaluate(&approved(), &input(ev));
        assert_eq!(d.outcome, Outcome::Hold);
        assert_eq!(d.checks.last().unwrap().verdict, Verdict::Fail);
    }

    #[test]
    fn late_cpe_roster_holds() {
        let mut ev = passing();
        ev[2] = roster(NOW, Some(START + CPE_ROSTER_WINDOW_MS + 1));
        let d = evaluate(&approved(), &input(ev));
        assert_eq!(d.outcome, Outcome::Hold);
        assert_eq!(d.checks.last().unwrap().kind, CheckKind::CpeRoster);
        assert_eq!(d.checks.last().unwrap().verdict, Verdict::Fail);

        // Still incomplete after the deadline is also late.
        let mut ev = passing();
        ev[2] = roster(NOW, None);
        let late = GateInput {
            now_ms: START + CPE_ROSTER_WINDOW_MS + 1,
            ..input(ev)
        };
        // Keep the other evidence fresh relative to the later clock.
        let late = GateInput {
            evidence: vec![
                upstream(late.now_ms, true),
                readback(late.now_ms, true),
                roster(late.now_ms, None),
                signal(late.now_ms, -60, 9),
            ],
            ..late
        };
        let d = evaluate(&approved(), &late);
        assert_eq!(d.outcome, Outcome::Hold);
        assert_eq!(d.checks.last().unwrap().verdict, Verdict::Fail);
    }

    #[test]
    fn cpe_roster_must_be_observed_after_stage_start() {
        let mut ev = passing();
        ev[2] = roster(START - 1, Some(START + 1_000));
        let before = evaluate(&approved(), &input(ev));
        assert_eq!(before.outcome, Outcome::Hold);
        assert_eq!(before.checks.last().unwrap().verdict, Verdict::Unknown);

        let mut ev = passing();
        ev[2] = roster(START + 1, Some(START + 1_000));
        let after = evaluate(&approved(), &input(ev));
        assert_eq!(after.outcome, Outcome::Pass);
        assert_eq!(after.checks[2].verdict, Verdict::Pass);
    }

    #[test]
    fn missing_or_down_upstream_pauses() {
        let mut ev = passing();
        ev[0] = upstream(NOW, false);
        let d = evaluate(&approved(), &input(ev));
        assert_eq!(d.outcome, Outcome::Pause);
        assert_eq!(d.checks.len(), 1);
        assert_eq!(d.target_state(StageKind::Ap), StageState::Paused);

        let mut ev = passing();
        ev.remove(0);
        let d = evaluate(&approved(), &input(ev));
        assert_eq!(d.outcome, Outcome::Pause);
        assert_eq!(d.checks[0].verdict, Verdict::Unknown);
    }

    #[tokio::test]
    async fn no_dispatch_on_hold_or_pause() {
        let calls = Cell::new(0);
        let mut ev = passing();
        ev[1] = readback(NOW, false);
        let hold = evaluate(&approved(), &input(ev));
        let r: Result<(), DispatchError> = guarded_dispatch(&hold, || {
            calls.set(calls.get() + 1);
            async {}
        })
        .await;
        assert!(matches!(r, Err(DispatchError::NotPassed(Outcome::Hold))));
        assert_eq!(calls.get(), 0);

        let mut ev = passing();
        ev[0] = upstream(NOW, false);
        let pause = evaluate(&approved(), &input(ev));
        let r: Result<(), DispatchError> = guarded_dispatch(&pause, || {
            calls.set(calls.get() + 1);
            async {}
        })
        .await;
        assert!(matches!(r, Err(DispatchError::NotPassed(Outcome::Pause))));
        assert_eq!(calls.get(), 0);

        let pass = evaluate(&approved(), &input(passing()));
        guarded_dispatch(&pass, || {
            calls.set(calls.get() + 1);
            async {}
        })
        .await
        .unwrap();
        assert_eq!(calls.get(), 1);
    }
}
