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
    Upstream(Stamped<bool>),
}

impl Evidence {
    pub(crate) fn observed_at_ms(&self) -> i64 {
        match self {
            Self::CpeRoster(e) => e.observed_at_ms,
            Self::ManagementReadback(e) | Self::Upstream(e) => e.observed_at_ms,
        }
    }
    pub(crate) const fn kind(&self) -> CheckKind {
        match self {
            Self::ManagementReadback(_) => CheckKind::ManagementReadback,
            Self::CpeRoster(_) => CheckKind::CpeRoster,
            Self::Upstream(_) => CheckKind::Upstream,
        }
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct GateConfig {
    pub(crate) max_evidence_age_ms: i64,
    pub(crate) require_signal_mcs: bool,
}

impl Default for GateConfig {
    fn default() -> Self {
        Self {
            max_evidence_age_ms: DEFAULT_MAX_EVIDENCE_AGE_MS,
            // Link-risk stages hold until a production Signal/MCS reader is approved.
            require_signal_mcs: true,
        }
    }
}

impl GateConfig {
    /// Safe baseline changes require real upstream, roster, and read-back
    /// evidence, while link-risk stages continue to require approved Signal/MCS.
    pub(crate) fn config_compliance() -> Self {
        Self {
            require_signal_mcs: false,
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

fn signal_mcs_check(_config: &GateConfig, _input: &GateInput) -> CheckResult {
    result(
        CheckKind::SignalMcs,
        Verdict::Unknown,
        "signal/MCS evidence is not available from an approved live source",
    )
}

/// Upstream first (pause), then stage checks in order, holding on the
/// first failed or unknown check.
pub(crate) fn evaluate(config: &GateConfig, input: &GateInput) -> GateDecision {
    evaluate_checks(config, input, true)
}

pub(crate) fn evaluate_preflight(config: &GateConfig, input: &GateInput) -> GateDecision {
    evaluate_checks(config, input, false)
}

fn evaluate_checks(config: &GateConfig, input: &GateInput, require_readback: bool) -> GateDecision {
    let upstream = upstream_check(config, input);
    if upstream.verdict != Verdict::Pass {
        return GateDecision {
            outcome: Outcome::Pause,
            checks: vec![upstream],
        };
    }
    let mut checks = vec![upstream];
    let mut check_fns: Vec<fn(&GateConfig, &GateInput) -> CheckResult> = vec![roster_check];
    if require_readback {
        check_fns.insert(0, readback_check);
    }
    if config.require_signal_mcs {
        check_fns.push(signal_mcs_check);
    }
    for check_fn in check_fns {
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
    fn approved() -> GateConfig {
        GateConfig::config_compliance()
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
        ]
    }

    #[test]
    fn safe_mode_passes_with_live_upstream_readback_and_roster() {
        let d = evaluate(&approved(), &input(passing()));
        assert_eq!(d.outcome, Outcome::Pass);
        assert_eq!(d.checks.len(), 3);
        assert!(d.allows_dispatch());
        assert_eq!(d.target_state(StageKind::Ap), StageState::ApPassed);
        assert_eq!(d.target_state(StageKind::Fleet), StageState::Complete);
    }

    #[test]
    fn safe_baseline_requires_live_core_evidence_without_signal_mcs() {
        let decision = evaluate(&GateConfig::config_compliance(), &input(passing()));
        assert_eq!(decision.outcome, Outcome::Pass);
        assert_eq!(decision.checks.len(), 3);
    }

    #[test]
    fn empty_live_roster_passes_when_observation_is_completed() {
        let evidence = vec![
            upstream(NOW, true),
            readback(NOW, true),
            Evidence::CpeRoster(stamped(
                EvidenceSource::RosterObservation,
                NOW,
                Roster {
                    expected: Vec::new(),
                    returned: Vec::new(),
                    completed_at_ms: Some(NOW),
                },
            )),
        ];
        let decision = evaluate(&GateConfig::config_compliance(), &input(evidence));
        assert_eq!(decision.outcome, Outcome::Pass);
    }

    #[test]
    fn link_risk_default_still_requires_approved_signal_mcs() {
        let decision = evaluate(&GateConfig::default(), &input(passing()));
        assert_eq!(decision.outcome, Outcome::Hold);
        assert_eq!(
            decision.checks.last().map(|check| check.kind),
            Some(CheckKind::SignalMcs)
        );
    }

    #[test]
    fn mismatched_upstream_source_pauses() {
        let mut ev = passing();
        ev[0] = Evidence::Upstream(stamped(EvidenceSource::ExecutorReadback, NOW, true));
        let d = evaluate(&GateConfig::default(), &input(ev));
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
