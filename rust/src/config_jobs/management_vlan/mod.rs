// used by B8f management VLAN recovery
#![cfg_attr(not(test), allow(dead_code))]

//! Management VLAN change plan: one AP group, fixed CPE -> AP -> upstream
//! port order, exact reverse revert order. Pure planning plus preview; all
//! writes happen in `supervised` through the staged executor seam.

use crate::config_jobs::supervised::SupervisedStep;
use std::collections::HashSet;

pub(crate) const CHANGE_CLASS: &str = "Can break CPE link";
pub(crate) const CPE_STEP: &str = "cpe";
pub(crate) const AP_STEP: &str = "ap";
pub(crate) const UPSTREAM_STEP: &str = "upstream_port";

#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct Request {
    pub(crate) ap_group_ids: Vec<i64>,
    pub(crate) cpe_ids: Vec<i64>,
    pub(crate) ap_id: i64,
    pub(crate) upstream_port_id: i64,
    pub(crate) old_vlan: u16,
    pub(crate) new_vlan: u16,
    pub(crate) snapshot_ref: Option<String>,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum Hold {
    NotOneApGroup,
    EmptyCpes,
    InvalidVlan,
    UnchangedVlan,
    InvalidTarget,
}

fn valid_targets(req: &Request) -> bool {
    let mut ids = HashSet::with_capacity(req.cpe_ids.len() + 2);
    req.cpe_ids.iter().all(|id| *id > 0 && ids.insert(*id))
        && req.ap_id > 0
        && req.upstream_port_id > 0
        && ids.insert(req.ap_id)
        && ids.insert(req.upstream_port_id)
        && req.ap_group_ids.iter().all(|id| *id > 0)
}

pub(crate) fn validate(req: &Request) -> Result<(), Hold> {
    if req.ap_group_ids.len() != 1 {
        return Err(Hold::NotOneApGroup);
    }
    if req.cpe_ids.is_empty() {
        return Err(Hold::EmptyCpes);
    }
    if !(1..=4094).contains(&req.old_vlan) || !(1..=4094).contains(&req.new_vlan) {
        return Err(Hold::InvalidVlan);
    }
    if req.old_vlan == req.new_vlan {
        return Err(Hold::UnchangedVlan);
    }
    if !valid_targets(req) {
        return Err(Hold::InvalidTarget);
    }
    Ok(())
}

/// Steps in apply order: CPEs, then AP, then upstream port.
pub(crate) fn steps(req: &Request) -> Result<Vec<SupervisedStep>, Hold> {
    validate(req)?;
    Ok(vec![
        SupervisedStep {
            label: CPE_STEP.into(),
            targets: req.cpe_ids.clone(),
            snapshot_ref: req.snapshot_ref.clone(),
        },
        SupervisedStep {
            label: AP_STEP.into(),
            targets: vec![req.ap_id],
            snapshot_ref: req.snapshot_ref.clone(),
        },
        SupervisedStep {
            label: UPSTREAM_STEP.into(),
            targets: vec![req.upstream_port_id],
            snapshot_ref: req.snapshot_ref.clone(),
        },
    ])
}

/// Revert is the exact reverse of apply: upstream, AP, CPE.
pub(crate) fn revert_labels(steps: &[SupervisedStep]) -> Vec<String> {
    steps.iter().rev().map(|s| s.label.clone()).collect()
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct Preview {
    pub(crate) cpe_ids: Vec<i64>,
    pub(crate) ap_id: i64,
    pub(crate) upstream_port_id: i64,
    pub(crate) steps: Vec<String>,
}

impl Preview {
    pub(crate) fn to_json(&self) -> serde_json::Value {
        serde_json::json!({
            "cpe_ids": self.cpe_ids,
            "ap_id": self.ap_id,
            "upstream_port_id": self.upstream_port_id,
            "change_class": CHANGE_CLASS,
            "steps": self.steps,
            "dry_run": true,
        })
    }
}

pub(crate) fn preview(req: &Request) -> Result<Preview, Hold> {
    let steps = steps(req)?;
    Ok(Preview {
        cpe_ids: req.cpe_ids.clone(),
        ap_id: req.ap_id,
        upstream_port_id: req.upstream_port_id,
        steps: steps.into_iter().map(|s| s.label).collect(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config_jobs::runner::{ReconcileOutcome, StageExecutor, WriteOutcome};
    use crate::config_jobs::supervised::*;
    use std::sync::Mutex;

    const NOW: i64 = 1_000_000;

    fn req() -> Request {
        Request {
            ap_group_ids: vec![7],
            cpe_ids: vec![21, 22],
            ap_id: 11,
            upstream_port_id: 31,
            old_vlan: 10,
            new_vlan: 20,
            snapshot_ref: Some("snap-test".into()),
        }
    }

    #[derive(Default)]
    struct FakeExec {
        applies: Mutex<Vec<WriteOutcome>>,
        rollbacks: Mutex<Vec<WriteOutcome>>,
        reconciles: Mutex<Vec<ReconcileOutcome>>,
        calls: Mutex<Vec<String>>,
    }
    impl FakeExec {
        fn calls(&self) -> Vec<String> {
            self.calls.lock().unwrap().clone()
        }
    }
    impl StageExecutor for FakeExec {
        fn outstanding_apply_attempt(
            &self,
            _j: i64,
        ) -> crate::config_jobs::supervised::BoxFut<'_, Option<i64>> {
            Box::pin(async { None })
        }
        fn outstanding_rollback_attempt(
            &self,
            _j: i64,
        ) -> crate::config_jobs::supervised::BoxFut<'_, Option<i64>> {
            Box::pin(async { None })
        }
        fn apply(
            &self,
            _j: i64,
            t: &[i64],
        ) -> crate::config_jobs::supervised::BoxFut<'_, WriteOutcome> {
            self.calls.lock().unwrap().push(format!("apply:{t:?}"));
            Box::pin(async move { self.applies.lock().unwrap().remove(0) })
        }
        fn rollback(
            &self,
            _j: i64,
            t: &[i64],
            _s: Option<&str>,
        ) -> crate::config_jobs::supervised::BoxFut<'_, WriteOutcome> {
            self.calls.lock().unwrap().push(format!("rollback:{t:?}"));
            Box::pin(async move { self.rollbacks.lock().unwrap().remove(0) })
        }
        fn reconcile(
            &self,
            _j: i64,
            a: i64,
        ) -> crate::config_jobs::supervised::BoxFut<'_, ReconcileOutcome> {
            self.calls.lock().unwrap().push(format!("reconcile:{a}"));
            Box::pin(async move { self.reconciles.lock().unwrap().remove(0) })
        }
    }

    struct FakeProbe {
        checks: Mutex<Vec<bool>>,
        current: Mutex<Vec<Option<String>>>,
    }
    impl FakeProbe {
        fn ok() -> Self {
            Self {
                checks: Mutex::new(vec![true; 64]),
                current: Mutex::new(vec![Some("vlan:10".into()); 64]),
            }
        }
    }
    impl PathProbe for FakeProbe {
        fn check(&self, _s: &str, _t: &[i64]) -> crate::config_jobs::supervised::BoxFut<'_, bool> {
            Box::pin(async move { self.checks.lock().unwrap().remove(0) })
        }
        fn current(
            &self,
            _s: &str,
            _t: &[i64],
        ) -> crate::config_jobs::supervised::BoxFut<'_, Option<String>> {
            Box::pin(async move { self.current.lock().unwrap().remove(0) })
        }
    }

    struct FakeWatchdog(bool);
    impl Watchdog for FakeWatchdog {
        fn arm(
            &self,
            _j: i64,
            _r: i64,
            _l: &str,
        ) -> crate::config_jobs::supervised::BoxFut<'_, bool> {
            let ok = self.0;
            Box::pin(async move { ok })
        }
    }

    fn approvals(steps: &[SupervisedStep]) -> Vec<Approval> {
        steps
            .iter()
            .map(|s| Approval {
                step: s.label.clone(),
                by: "operator".into(),
                at_ms: NOW,
            })
            .collect()
    }
    fn recovery() -> RecoveryEvidence {
        RecoveryEvidence {
            local_recovery: "local-console".into(),
            watchdog_proven: true,
            revert_after_ms: 300_000,
            observed_at_ms: NOW,
            bench: vec![BenchEvidence {
                model: "test-model".into(),
                firmware: "test-firmware".into(),
                target_ids: vec![21, 22, 11, 31],
                passed: true,
                observed_at_ms: NOW,
            }],
            upstream: UpstreamEvidence::ApprovedIntegration("upstream-v1".into()),
        }
    }
    fn verified(id: i64) -> WriteOutcome {
        WriteOutcome::Verified { attempt_id: id }
    }

    #[test]
    fn preview_reports_order_and_change_class() {
        let p = preview(&req()).unwrap();
        let j = p.to_json();
        assert_eq!(j["change_class"], "Can break CPE link");
        assert_eq!(p.steps, vec!["cpe", "ap", "upstream_port"]);
        assert_eq!(
            revert_labels(&steps(&req()).unwrap()),
            vec!["upstream_port", "ap", "cpe"]
        );
    }

    #[test]
    fn planning_holds_without_one_ap_group_or_valid_vlan() {
        let mut r = req();
        r.ap_group_ids = vec![7, 8];
        assert_eq!(validate(&r), Err(Hold::NotOneApGroup));
        let mut r = req();
        r.old_vlan = r.new_vlan;
        assert_eq!(validate(&r), Err(Hold::UnchangedVlan));
        let mut r = req();
        r.new_vlan = 4095;
        assert_eq!(validate(&r), Err(Hold::InvalidVlan));
    }

    #[tokio::test]
    async fn happy_path_applies_cpe_ap_upstream_in_order() {
        let steps = steps(&req()).unwrap();
        let exec = FakeExec {
            applies: Mutex::new(vec![verified(1), verified(2), verified(3)]),
            ..Default::default()
        };
        let probe = FakeProbe::ok();
        let report = run(
            &exec,
            &probe,
            &FakeWatchdog(true),
            1,
            &steps,
            &approvals(&steps),
            &recovery(),
            NOW,
            60_000,
            false,
            &[
                ("cpe", "vlan:10"),
                ("ap", "vlan:10"),
                ("upstream_port", "vlan:10"),
            ],
        )
        .await;
        assert_eq!(report.state, State::Complete);
        assert_eq!(report.applied, vec!["cpe", "ap", "upstream_port"]);
        assert_eq!(
            exec.calls(),
            vec!["apply:[21, 22]", "apply:[11]", "apply:[31]"]
        );
    }

    #[tokio::test]
    async fn missing_approval_and_missing_recovery_hold_with_zero_writes() {
        let steps = steps(&req()).unwrap();
        let exec = FakeExec::default();
        let probe = FakeProbe::ok();
        let mut only = approvals(&steps);
        only.retain(|a| a.step != "ap");
        let report = run(
            &exec,
            &probe,
            &FakeWatchdog(true),
            1,
            &steps,
            &only,
            &recovery(),
            NOW,
            60_000,
            false,
            &[
                ("cpe", "vlan:10"),
                ("ap", "vlan:10"),
                ("upstream_port", "vlan:10"),
            ],
        )
        .await;
        assert_eq!(report.state, State::Held);
        assert_eq!(report.events[0].reason, "approval_missing");
        assert_eq!(report.events[0].to_json()["type"], "stage_held");
        assert_eq!(exec.calls(), Vec::<String>::new());

        let mut rec = recovery();
        rec.watchdog_proven = false;
        let report = run(
            &exec,
            &probe,
            &FakeWatchdog(true),
            1,
            &steps,
            &approvals(&steps),
            &rec,
            NOW,
            60_000,
            false,
            &[
                ("cpe", "vlan:10"),
                ("ap", "vlan:10"),
                ("upstream_port", "vlan:10"),
            ],
        )
        .await;
        assert_eq!(report.events[0].reason, "recovery_unverified");
        assert_eq!(exec.calls(), Vec::<String>::new());
    }

    #[tokio::test]
    async fn pre_write_path_check_failure_holds_with_zero_executor_writes() {
        let steps = steps(&req()).unwrap();
        let exec = FakeExec::default();
        let probe = FakeProbe {
            checks: Mutex::new(vec![false]),
            current: Mutex::new(vec![Some("vlan:10".into())]),
        };
        let report = run(
            &exec,
            &probe,
            &FakeWatchdog(true),
            1,
            &steps,
            &approvals(&steps),
            &recovery(),
            NOW,
            60_000,
            false,
            &[
                ("cpe", "vlan:10"),
                ("ap", "vlan:10"),
                ("upstream_port", "vlan:10"),
            ],
        )
        .await;
        assert_eq!(report.state, State::Held);
        assert!(
            report
                .events
                .iter()
                .any(|event| event.reason == "management_path_down")
        );
        assert_eq!(exec.calls(), Vec::<String>::new());
    }

    #[tokio::test]
    async fn stale_evidence_and_unproven_watchdog_hold_zero_writes() {
        let steps = steps(&req()).unwrap();
        let exec = FakeExec::default();
        let probe = FakeProbe::ok();
        let mut rec = recovery();
        rec.observed_at_ms = NOW - 120_000;
        let report = run(
            &exec,
            &probe,
            &FakeWatchdog(true),
            1,
            &steps,
            &approvals(&steps),
            &rec,
            NOW,
            60_000,
            false,
            &[
                ("cpe", "vlan:10"),
                ("ap", "vlan:10"),
                ("upstream_port", "vlan:10"),
            ],
        )
        .await;
        assert_eq!(report.events[0].reason, "recovery_unverified");
        let report = run(
            &exec,
            &probe,
            &FakeWatchdog(false),
            1,
            &steps,
            &approvals(&steps),
            &recovery(),
            NOW,
            60_000,
            false,
            &[
                ("cpe", "vlan:10"),
                ("ap", "vlan:10"),
                ("upstream_port", "vlan:10"),
            ],
        )
        .await;
        assert_eq!(report.events.last().unwrap().reason, "watchdog_unproven");
        assert_eq!(exec.calls(), Vec::<String>::new());
        let mut rec = recovery();
        rec.bench.clear();
        let report = run(
            &exec,
            &probe,
            &FakeWatchdog(true),
            1,
            &steps,
            &approvals(&steps),
            &rec,
            NOW,
            60_000,
            false,
            &[
                ("cpe", "vlan:10"),
                ("ap", "vlan:10"),
                ("upstream_port", "vlan:10"),
            ],
        )
        .await;
        assert_eq!(report.events[0].reason, "bench_unverified");
        assert_eq!(exec.calls(), Vec::<String>::new());
    }

    #[tokio::test]
    async fn dry_run_and_unverified_upstream_hold_or_report_without_writes() {
        let steps = steps(&req()).unwrap();
        let exec = FakeExec::default();
        let probe = FakeProbe::ok();
        let report = run(
            &exec,
            &probe,
            &FakeWatchdog(true),
            1,
            &steps,
            &approvals(&steps),
            &recovery(),
            NOW,
            60_000,
            true,
            &[
                ("cpe", "vlan:10"),
                ("ap", "vlan:10"),
                ("upstream_port", "vlan:10"),
            ],
        )
        .await;
        assert_eq!(report.state, State::DryRun);
        let mut rec = recovery();
        rec.upstream = UpstreamEvidence::OperatorStep {
            by: "operator".into(),
            at_ms: NOW,
        };
        let report = run(
            &exec,
            &probe,
            &FakeWatchdog(true),
            1,
            &steps,
            &approvals(&steps),
            &rec,
            NOW,
            60_000,
            true,
            &[
                ("cpe", "vlan:10"),
                ("ap", "vlan:10"),
                ("upstream_port", "vlan:10"),
            ],
        )
        .await;
        assert_eq!(report.state, State::DryRun);
        rec.upstream = UpstreamEvidence::ApprovedIntegration(" ".into());
        let report = run(
            &exec,
            &probe,
            &FakeWatchdog(true),
            1,
            &steps,
            &approvals(&steps),
            &rec,
            NOW,
            60_000,
            false,
            &[
                ("cpe", "vlan:10"),
                ("ap", "vlan:10"),
                ("upstream_port", "vlan:10"),
            ],
        )
        .await;
        assert_eq!(report.events[0].reason, "upstream_unverified");
        assert_eq!(exec.calls(), Vec::<String>::new());
    }

    #[tokio::test]
    async fn probe_loss_reverts_in_reverse_order_verified() {
        let steps = steps(&req()).unwrap();
        let exec = FakeExec {
            applies: Mutex::new(vec![verified(1), verified(2)]),
            rollbacks: Mutex::new(vec![verified(3), verified(4)]),
            ..Default::default()
        };
        // Checks: pre/post CPE, pre/post AP (fails), then revert AP and CPE.
        let probe = FakeProbe {
            checks: Mutex::new(vec![true, true, true, false, true, true]),
            current: Mutex::new(vec![Some("vlan:10".into()); 8]),
        };
        let report = run(
            &exec,
            &probe,
            &FakeWatchdog(true),
            1,
            &steps,
            &approvals(&steps),
            &recovery(),
            NOW,
            60_000,
            false,
            &[
                ("cpe", "vlan:10"),
                ("ap", "vlan:10"),
                ("upstream_port", "vlan:10"),
            ],
        )
        .await;
        assert_eq!(report.state, State::Reverted);
        assert_eq!(report.reverted, vec!["ap", "cpe"]);
        assert_eq!(
            exec.calls(),
            vec![
                "apply:[21, 22]",
                "apply:[11]",
                "rollback:[11]",
                "rollback:[21, 22]"
            ]
        );
    }

    #[tokio::test]
    async fn pre_step_path_loss_reverts_completed_step_and_holds() {
        let steps = steps(&req()).unwrap();
        let exec = FakeExec {
            applies: Mutex::new(vec![verified(1)]),
            rollbacks: Mutex::new(vec![verified(2)]),
            ..Default::default()
        };
        let probe = FakeProbe {
            checks: Mutex::new(vec![true, true, false, true]),
            current: Mutex::new(vec![Some("vlan:10".into()); 4]),
        };
        let report = run(
            &exec,
            &probe,
            &FakeWatchdog(true),
            1,
            &steps,
            &approvals(&steps),
            &recovery(),
            NOW,
            60_000,
            false,
            &[
                ("cpe", "vlan:10"),
                ("ap", "vlan:10"),
                ("upstream_port", "vlan:10"),
            ],
        )
        .await;
        assert_eq!(report.state, State::Held);
        assert_eq!(report.applied, vec!["cpe"]);
        assert_eq!(report.reverted, vec!["cpe"]);
        assert!(report.events.iter().any(|event| {
            event.reason == "management_path_down" && event.step.as_deref() == Some("ap")
        }));
        assert_eq!(exec.calls(), vec!["apply:[21, 22]", "rollback:[21, 22]"]);
    }

    #[tokio::test]
    async fn pre_step_path_loss_keeps_recovery_pending_when_revert_is_unverified() {
        let steps = steps(&req()).unwrap();
        let exec = FakeExec {
            applies: Mutex::new(vec![verified(1)]),
            rollbacks: Mutex::new(vec![WriteOutcome::Uncertain { attempt_id: 2 }]),
            ..Default::default()
        };
        let probe = FakeProbe {
            checks: Mutex::new(vec![true, true, false]),
            current: Mutex::new(vec![Some("vlan:10".into()); 4]),
        };
        let report = run(
            &exec,
            &probe,
            &FakeWatchdog(true),
            1,
            &steps,
            &approvals(&steps),
            &recovery(),
            NOW,
            60_000,
            false,
            &[
                ("cpe", "vlan:10"),
                ("ap", "vlan:10"),
                ("upstream_port", "vlan:10"),
            ],
        )
        .await;
        assert_eq!(report.state, State::RecoveryPending);
        assert_eq!(report.reverted, Vec::<String>::new());
        assert!(report.events.iter().any(|event| {
            event.reason == "management_path_down" && event.step.as_deref() == Some("ap")
        }));
        assert!(
            report
                .events
                .iter()
                .any(|event| event.reason == "revert_unverified")
        );
        assert_eq!(exec.calls(), vec!["apply:[21, 22]", "rollback:[21, 22]"]);
    }

    #[tokio::test]
    async fn failed_stage_is_not_rolled_back_and_earlier_stages_revert_in_reverse() {
        let steps = steps(&req()).unwrap();
        let expected_current: &[(&str, &str)] = &[
            ("cpe", "vlan:10"),
            ("ap", "vlan:10"),
            ("upstream_port", "vlan:10"),
        ];
        // CPE and AP verify; the upstream_port apply fails with no effect.
        let exec = FakeExec {
            applies: Mutex::new(vec![
                verified(1),
                verified(2),
                WriteOutcome::Failed { attempt_id: 3 },
            ]),
            rollbacks: Mutex::new(vec![verified(4), verified(5)]),
            ..Default::default()
        };
        let probe = FakeProbe::ok();
        let report = run(
            &exec,
            &probe,
            &FakeWatchdog(true),
            1,
            &steps,
            &approvals(&steps),
            &recovery(),
            NOW,
            60_000,
            false,
            expected_current,
        )
        .await;
        assert_eq!(report.state, State::Reverted);
        assert_eq!(report.applied, vec!["cpe", "ap"]);
        assert_eq!(report.reverted, vec!["ap", "cpe"]);
        assert_eq!(
            exec.calls(),
            vec![
                "apply:[21, 22]",
                "apply:[11]",
                "apply:[31]",
                "rollback:[11]",
                "rollback:[21, 22]",
            ]
        );
        assert!(!exec.calls().iter().any(|c| c == "rollback:[31]"));

        // Unverified reversion of an earlier stage keeps RecoveryPending,
        // and the failed stage is still not rolled back.
        let exec = FakeExec {
            applies: Mutex::new(vec![
                verified(1),
                verified(2),
                WriteOutcome::Failed { attempt_id: 3 },
            ]),
            rollbacks: Mutex::new(vec![WriteOutcome::Uncertain { attempt_id: 4 }]),
            ..Default::default()
        };
        let probe = FakeProbe::ok();
        let report = run(
            &exec,
            &probe,
            &FakeWatchdog(true),
            1,
            &steps,
            &approvals(&steps),
            &recovery(),
            NOW,
            60_000,
            false,
            expected_current,
        )
        .await;
        assert_eq!(report.state, State::RecoveryPending);
        assert_eq!(report.reverted, Vec::<String>::new());
        assert_eq!(
            exec.calls(),
            vec![
                "apply:[21, 22]",
                "apply:[11]",
                "apply:[31]",
                "rollback:[11]",
            ]
        );
    }

    #[tokio::test]
    async fn timer_expiry_alone_does_not_prove_revert() {
        let steps = steps(&req()).unwrap();
        let exec = FakeExec {
            applies: Mutex::new(vec![verified(1), WriteOutcome::Failed { attempt_id: 2 }]),
            rollbacks: Mutex::new(vec![WriteOutcome::Uncertain { attempt_id: 3 }]),
            ..Default::default()
        };
        let probe = FakeProbe::ok();
        let report = run(
            &exec,
            &probe,
            &FakeWatchdog(true),
            1,
            &steps,
            &approvals(&steps),
            &recovery(),
            NOW,
            60_000,
            false,
            &[
                ("cpe", "vlan:10"),
                ("ap", "vlan:10"),
                ("upstream_port", "vlan:10"),
            ],
        )
        .await;
        assert_eq!(report.state, State::RecoveryPending);
        assert_eq!(report.reverted, Vec::<String>::new());
    }

    #[tokio::test]
    async fn uncertain_apply_reconciles_without_rewrite() {
        let steps = steps(&req()).unwrap();
        let exec = FakeExec {
            applies: Mutex::new(vec![verified(1), WriteOutcome::Uncertain { attempt_id: 9 }]),
            rollbacks: Mutex::new(vec![verified(4)]),
            reconciles: Mutex::new(vec![ReconcileOutcome::StillUnknown { attempt_id: 9 }]),
            ..Default::default()
        };
        let probe = FakeProbe::ok();
        let report = run(
            &exec,
            &probe,
            &FakeWatchdog(true),
            1,
            &steps,
            &approvals(&steps),
            &recovery(),
            NOW,
            60_000,
            false,
            &[
                ("cpe", "vlan:10"),
                ("ap", "vlan:10"),
                ("upstream_port", "vlan:10"),
            ],
        )
        .await;
        assert_eq!(report.state, State::RecoveryPending);
        assert_eq!(
            exec.calls()
                .iter()
                .filter(|c| c.starts_with("apply"))
                .count(),
            2
        );
        assert!(exec.calls().iter().any(|c| c == "reconcile:9"));
    }

    #[tokio::test]
    async fn retry_reread_mismatch_holds() {
        let step = steps(&req()).unwrap().remove(0);
        let probe = FakeProbe {
            checks: Mutex::new(vec![]),
            current: Mutex::new(vec![Some("vlan:999".into())]),
        };
        assert!(!ready_to_retry(&probe, &step, "vlan:10").await);
    }
}
