use super::*;
use std::sync::Mutex;

fn managed(field: &str, expected: Value, rev: i64) -> Managed {
    Managed {
        device_id: 7,
        field: field.into(),
        expected,
        revision: rev,
        assignment_id: 1,
        source_level: "site".into(),
        source_id: "3".into(),
    }
}
fn obs(v: Value) -> Observed {
    Observed {
        value: Some(v),
        source: ObservedSource::DeviceReadback,
        at_ms: 1_000,
    }
}
fn drift_plan(rev: i64) -> (Vec<Assessment>, Vec<Plan>) {
    let a = classify(
        &managed("ntp", json!("192.0.2.10"), rev),
        Some(&obs(json!("192.0.2.99"))),
        ChangeClass::Safe,
        2_000,
    );
    let p = plan(std::slice::from_ref(&a));
    (vec![a], p)
}

#[test]
fn normalization_makes_compliant() {
    let a = classify(
        &managed("ntp", json!("Example.COM."), 1),
        Some(&obs(json!(" example.com "))),
        ChangeClass::Safe,
        2_000,
    );
    assert_eq!(a.status, Status::Compliant);
    assert_eq!(a.action, Action::None);
}

#[test]
fn safe_drift_queues_once_and_newer_revision_wins() {
    let (_, p) = drift_plan(1);
    assert_eq!(p.len(), 1);
    assert_eq!(p[0].key.as_str(), "7:ntp:1");
    let a1 = classify(
        &managed("ntp", json!("192.0.2.10"), 1),
        Some(&obs(json!("192.0.2.99"))),
        ChangeClass::Safe,
        2_000,
    );
    let a2 = classify(
        &managed("ntp", json!("192.0.2.11"), 2),
        Some(&obs(json!("192.0.2.99"))),
        ChangeClass::Safe,
        2_000,
    );
    let p = plan(&[a1, a2]);
    assert_eq!(p.len(), 1);
    assert_eq!(p[0].key.revision, 2);
}

#[test]
fn non_safe_and_unknown_class_hold() {
    for c in [
        ChangeClass::BriefCpeDrop,
        ChangeClass::CanBreakCpeLink,
        ChangeClass::Unknown,
    ] {
        let a = classify(
            &managed("syslog", json!("192.0.2.20"), 1),
            Some(&obs(json!("192.0.2.21"))),
            c,
            2_000,
        );
        assert_eq!(
            (a.status, a.action),
            (Status::Drift, Action::HeldForApproval)
        );
        assert_eq!(plan(std::slice::from_ref(&a)).len(), 0);
    }
}

#[test]
fn non_baseline_field_never_queues() {
    let a = classify(
        &managed("channel", json!(11), 1),
        Some(&obs(json!(6))),
        ChangeClass::Safe,
        2_000,
    );
    assert_eq!(a.action, Action::HeldForApproval);
    assert_eq!(plan(std::slice::from_ref(&a)).len(), 0);
}

#[test]
fn missing_stale_unverified_are_unknown() {
    let m = managed("ntp", json!("192.0.2.10"), 1);
    assert_eq!(
        classify(&m, None, ChangeClass::Safe, 2_000).status,
        Status::Unknown
    );
    let stale = Observed {
        at_ms: 0,
        ..obs(json!("192.0.2.99"))
    };
    assert_eq!(
        classify(&m, Some(&stale), ChangeClass::Safe, MAX_EVIDENCE_AGE_MS + 1).status,
        Status::Unknown
    );
    let un = Observed {
        source: ObservedSource::Unverified,
        ..obs(json!("192.0.2.99"))
    };
    assert_eq!(
        classify(&m, Some(&un), ChangeClass::Safe, 2_000).status,
        Status::Unknown
    );
}

#[test]
fn secret_compares_by_reference_only() {
    let m = managed("snmp", json!({"secret":{"id":"ref-a","version":2}}), 1);
    let same = classify(
        &m,
        Some(&obs(json!({"secret":{"id":"ref-a","version":2}}))),
        ChangeClass::Safe,
        2_000,
    );
    assert_eq!(same.status, Status::Compliant);
    let plain = classify(&m, Some(&obs(json!("plain"))), ChangeClass::Safe, 2_000);
    assert_eq!(plain.status, Status::Unknown);
    let diff = classify(
        &m,
        Some(&obs(json!({"secret":{"id":"ref-a","version":3}}))),
        ChangeClass::Safe,
        2_000,
    );
    assert_eq!(
        (diff.status, diff.action),
        (Status::Drift, Action::QueueSafe)
    );
}

#[test]
fn pagination_and_response_shape() {
    let v: Vec<_> = (0..3)
        .map(|i| {
            classify(
                &managed("ntp", json!(format!("192.0.2.1{i}")), 1),
                Some(&obs(json!("192.0.2.10"))),
                ChangeClass::Safe,
                2_000,
            )
        })
        .collect();
    let p = page(&v, 0, 2);
    assert_eq!((p.items.len(), p.next_offset, p.total), (2, Some(2), 3));
    let r = drift_response(&v, 0, 2);
    assert_eq!(r["items"][0]["source_level"], "site");
    assert_eq!(r["total"], 3);
}

struct FakeQueue {
    keys: Mutex<Vec<String>>,
    outcomes: Mutex<Vec<Option<i64>>>,
}
impl JobQueue for FakeQueue {
    fn enqueue(&self, p: &Plan) -> BoxFut<'_, Option<i64>> {
        let k = p.key.as_str();
        Box::pin(async move {
            self.keys.lock().unwrap().push(k);
            self.outcomes.lock().unwrap().remove(0)
        })
    }
}
struct FakeRunner {
    applies: Mutex<i32>,
    apply_outcome: FixOutcome,
    reconcile_outcome: FixOutcome,
    reconciled: Mutex<i32>,
}
impl FakeRunner {
    fn new(o: FixOutcome) -> Self {
        Self::with_outcomes(o, o)
    }
    fn with_outcomes(apply_outcome: FixOutcome, reconcile_outcome: FixOutcome) -> Self {
        Self {
            applies: Mutex::new(0),
            apply_outcome,
            reconcile_outcome,
            reconciled: Mutex::new(0),
        }
    }
}
impl FixRunner for FakeRunner {
    fn apply(&self, _: i64, _: &Plan) -> BoxFut<'_, FixOutcome> {
        *self.applies.lock().unwrap() += 1;
        Box::pin(async move { self.apply_outcome })
    }
    fn reconcile(&self, _: i64, _: &Plan) -> BoxFut<'_, FixOutcome> {
        *self.reconciled.lock().unwrap() += 1;
        Box::pin(async move { self.reconcile_outcome })
    }
}

// fake serials note: fixture IPs are documentation-range only (192.0.2.0/24), no real devices/secrets.
#[tokio::test]
async fn queue_run_window_rules() {
    let (_, plans) = drift_plan(1);
    let q = FakeQueue {
        keys: Mutex::new(vec![]),
        outcomes: Mutex::new(vec![None, Some(42)]),
    };
    let mut seen = BTreeSet::new();
    let failed_enqueue = queue_plans(&q, &plans, &mut seen).await;
    assert_eq!(failed_enqueue, Vec::<(Plan, i64)>::new());
    assert!(seen.is_empty());
    let queued = queue_plans(&q, &plans, &mut seen).await;
    assert_eq!(queued.len(), 1);
    let again = queue_plans(&q, &plans, &mut seen).await;
    assert_eq!(again.len(), 0);
    assert_eq!(q.keys.lock().unwrap().len(), 2);
    let win = Window {
        opens_at_ms: 0,
        closes_at_ms: 10_000,
    };
    let r = FakeRunner::new(FixOutcome::Verified);
    let out = run_window(&r, &queued, &|_, _| 1, win, 2_000).await;
    assert_eq!(*r.applies.lock().unwrap(), 1);
    assert_eq!(out[0].outcome, OUTCOME_FIXED);
    assert_eq!(out[0].reason, "standards_drift");
    assert_eq!(
        (out[0].audit_action, out[0].audit_actor),
        (Some(AUDIT_ACTION), Some(AUDIT_ACTOR))
    );
    // out of window: zero writes
    let r2 = FakeRunner::new(FixOutcome::Verified);
    let out = run_window(&r2, &queued, &|_, _| 1, win, 99_999).await;
    assert_eq!(*r2.applies.lock().unwrap(), 0);
    assert_eq!(out[0].outcome, "held");
    // newer revision invalidates: zero writes
    let r3 = FakeRunner::new(FixOutcome::Verified);
    run_window(&r3, &queued, &|_, _| 2, win, 2_000).await;
    assert_eq!(*r3.applies.lock().unwrap(), 0);
    // uncertain apply: reconcile once, never re-write, verified read-back records the audit result
    let r4 = FakeRunner::with_outcomes(FixOutcome::Uncertain, FixOutcome::Verified);
    let out = run_window(&r4, &queued, &|_, _| 1, win, 2_000).await;
    assert_eq!(*r4.applies.lock().unwrap(), 1);
    assert_eq!(*r4.reconciled.lock().unwrap(), 1);
    assert_eq!(out[0].outcome, OUTCOME_FIXED);
    assert_eq!(
        (out[0].audit_action, out[0].audit_actor),
        (Some(AUDIT_ACTION), Some(AUDIT_ACTOR))
    );
    // An inconclusive read-back holds the plan without another write.
    let r4 = FakeRunner::with_outcomes(FixOutcome::Uncertain, FixOutcome::Failed);
    let out = run_window(&r4, &queued, &|_, _| 1, win, 2_000).await;
    assert_eq!(*r4.applies.lock().unwrap(), 1);
    assert_eq!(*r4.reconciled.lock().unwrap(), 1);
    assert_eq!(out[0].outcome, "held");
    assert_eq!(out[0].audit_action, None);
    // failed: held, no audit
    let r5 = FakeRunner::new(FixOutcome::Failed);
    let out = run_window(&r5, &queued, &|_, _| 1, win, 2_000).await;
    assert_eq!(out[0].outcome, "held");
    assert_eq!(out[0].audit_action, None);
}
