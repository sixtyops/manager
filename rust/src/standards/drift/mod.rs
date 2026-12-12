//! Managed-field drift detection and safe next-window correction policy.

mod eval;
pub(crate) use eval::router;

#[cfg(test)]
use std::collections::BTreeMap;
#[cfg(test)]
use std::{collections::BTreeSet, future::Future, pin::Pin};

use serde::Serialize;
use serde_json::Value;
#[cfg(test)]
use serde_json::json;

use crate::auth::standards::capability::ChangeClass;

pub(crate) const MAX_EVIDENCE_AGE_MS: i64 = 60_000;
#[cfg(test)]
pub(crate) const AUDIT_ACTION: &str = "standards_drift_autofix";
#[cfg(test)]
pub(crate) const AUDIT_ACTOR: &str = "scheduler";
#[cfg(test)]
pub(crate) const REASON: &str = "standards_drift";
#[cfg(test)]
pub(crate) const OUTCOME_FIXED: &str = "fixed_next_window";
const BASELINE: [&str; 3] = ["ntp", "syslog", "snmp"];
#[cfg(test)]
type BoxFut<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

/// Expected value resolved by B8a scope resolution for one device field.
#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct Managed {
    pub device_id: i64,
    pub field: String,
    pub expected: Value,
    pub revision: i64,
    pub assignment_id: i64,
    pub source_level: String,
    pub source_id: String,
}

/// Normalized observed value plus provenance.
#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct Observed {
    pub value: Option<Value>, // None => no usable reading
    pub source: ObservedSource,
    pub at_ms: i64,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum ObservedSource {
    DeviceReadback,
    #[cfg(test)]
    Unverified,
}
impl ObservedSource {
    pub(crate) fn label(self) -> &'static str {
        match self {
            Self::DeviceReadback => "device_readback",
            #[cfg(test)]
            Self::Unverified => "unverified",
        }
    }
    #[cfg(test)]
    fn trusted(self) -> bool {
        !matches!(self, Self::Unverified)
    }
    #[cfg(not(test))]
    fn trusted(self) -> bool {
        matches!(self, Self::DeviceReadback)
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum Status {
    Compliant,
    Drift,
    Unknown,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum Action {
    None,
    QueueSafe,
    HeldForApproval,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize)]
pub(crate) struct Assessment {
    pub device_id: i64,
    pub field: String,
    pub status: Status,
    pub source: String,
    pub source_level: String,
    pub source_id: String,
    pub revision: i64,
    pub assignment_id: i64,
    #[serde(skip)]
    pub action: Action,
    #[serde(skip)]
    pub expected: Value,
}

/// Normalize hosts (trim, trailing dot, case) and other JSON scalars.
fn normalize(field: &str, value: &Value) -> Value {
    match value {
        Value::String(s) if matches!(field, "ntp" | "syslog") => {
            Value::String(s.trim().trim_end_matches('.').to_ascii_lowercase())
        }
        Value::String(s) => Value::String(s.trim().to_string()),
        Value::Object(_) | Value::Array(_) => value.clone(),
        other => other.clone(),
    }
}

fn secret_ref(value: &Value) -> Option<(String, i64)> {
    let r = value.get("secret")?;
    Some((
        r.get("id")?.as_str()?.to_string(),
        r.get("version")?.as_i64()?,
    ))
}

/// Compare expected vs observed. Secret expected values are only
/// comparable to an observed secret reference; anything else is unknown.
fn matches(field: &str, expected: &Value, observed: &Value) -> Option<bool> {
    if let Some((id, version)) = secret_ref(expected) {
        return secret_ref(observed).map(|o| o == (id, version));
    }
    if secret_ref(observed).is_some() {
        return Some(false);
    }
    Some(normalize(field, expected) == normalize(field, observed))
}

/// Classify one managed field. `class` is the B8a capability verdict
/// (proven Safe only when capability evidence exists). Missing, stale
/// or unverified evidence fails closed to Unknown with no queueing.
pub(crate) fn classify(
    m: &Managed,
    observed: Option<&Observed>,
    class: ChangeClass,
    now_ms: i64,
) -> Assessment {
    let base = |status: Status, source: &str, action: Action| Assessment {
        device_id: m.device_id,
        field: m.field.clone(),
        status,
        source: source.to_string(),
        source_level: m.source_level.clone(),
        source_id: m.source_id.clone(),
        revision: m.revision,
        assignment_id: m.assignment_id,
        action,
        expected: m.expected.clone(),
    };
    let Some(obs) = observed.filter(|o| o.value.is_some()) else {
        return base(Status::Unknown, "missing", Action::HeldForApproval);
    };
    if !obs.source.trusted() {
        return base(Status::Unknown, "unverified", Action::HeldForApproval);
    }
    if now_ms.saturating_sub(obs.at_ms) > MAX_EVIDENCE_AGE_MS || obs.at_ms > now_ms {
        return base(Status::Unknown, "stale", Action::HeldForApproval);
    }
    let src = obs.source.label();
    let Some(value) = obs.value.as_ref() else {
        return base(Status::Unknown, "missing", Action::HeldForApproval);
    };
    match matches(&m.field, &m.expected, value) {
        None => base(Status::Unknown, src, Action::HeldForApproval),
        Some(true) => base(Status::Compliant, src, Action::None),
        Some(false) => {
            if BASELINE.contains(&m.field.as_str()) && class == ChangeClass::Safe {
                base(Status::Drift, src, Action::QueueSafe)
            } else {
                base(Status::Drift, src, Action::HeldForApproval)
            }
        }
    }
}

/// Idempotency key for one queued correction.
#[derive(Clone, Debug, Eq, Ord, PartialEq, PartialOrd)]
pub(crate) struct PlanKey {
    pub device_id: i64,
    pub field: String,
    pub revision: i64,
}
impl PlanKey {
    pub(crate) fn as_str(&self) -> String {
        format!("{}:{}:{}", self.device_id, self.field, self.revision)
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct Plan {
    pub key: PlanKey,
    pub expected: Value,
    pub assignment_id: i64,
}

/// Build at most one plan per device+field. A newer revision
/// invalidates older plans for the same device+field.
#[cfg(test)]
pub(crate) fn plan(assessments: &[Assessment]) -> Vec<Plan> {
    let mut best: BTreeMap<(i64, String), Plan> = BTreeMap::new();
    for a in assessments.iter().filter(|a| a.action == Action::QueueSafe) {
        let key = PlanKey {
            device_id: a.device_id,
            field: a.field.clone(),
            revision: a.revision,
        };
        let p = Plan {
            key: key.clone(),
            expected: a.expected.clone(),
            assignment_id: a.assignment_id,
        };
        match best.get(&(key.device_id, key.field.clone())) {
            Some(old) if old.key.revision >= key.revision => {}
            _ => {
                best.insert((key.device_id, key.field.clone()), p);
            }
        }
    }
    best.into_values().collect()
}

/// Page compliance results (offset cursor).
#[derive(Serialize)]
#[cfg(test)]
pub(crate) struct Page {
    pub items: Vec<Assessment>,
    pub next_offset: Option<usize>,
    pub total: usize,
}
#[cfg(test)]
pub(crate) fn page(all: &[Assessment], offset: usize, limit: usize) -> Page {
    let limit = limit.clamp(1, 200);
    let items: Vec<Assessment> = all.iter().skip(offset).take(limit).cloned().collect();
    let next = (offset + items.len() < all.len()).then_some(offset + items.len());
    Page {
        items,
        next_offset: next,
        total: all.len(),
    }
}

/// GET /api/standards/drift payload: expected values with status/source.
/// Integrator mounts this; listing never writes.
#[cfg(test)]
pub(crate) fn drift_response(all: &[Assessment], offset: usize, limit: usize) -> Value {
    let p = page(all, offset, limit);
    let items: Vec<Value> = p
        .items
        .iter()
        .map(|a| {
            json!({"device_id":a.device_id,"field":a.field,"expected":a.expected,
                   "status":a.status,"source":a.source,"source_level":a.source_level,
                   "source_id":a.source_id,"revision":a.revision,"assignment_id":a.assignment_id})
        })
        .collect();
    json!({"items":items,"next_offset":p.next_offset,"total":p.total})
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[cfg(test)]
pub(crate) struct Window {
    pub opens_at_ms: i64,
    pub closes_at_ms: i64,
}
#[cfg(test)]
impl Window {
    fn contains(self, now_ms: i64) -> bool {
        self.opens_at_ms <= now_ms && now_ms < self.closes_at_ms
    }
}

/// Queue seam: production inserts one staged job (reason above) keyed
/// by `PlanKey`; tests use a fake. Returns the job id.
#[cfg(test)]
pub(crate) trait JobQueue: Send + Sync {
    fn enqueue(&self, plan: &Plan) -> BoxFut<'_, Option<i64>>;
}

/// Runner seam for the staged drift wiring planned in B8d2 (#1235).
/// Uncertain means: reconcile, never re-write.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[cfg(test)]
pub(crate) enum FixOutcome {
    Verified,
    Uncertain,
    Failed,
}
#[cfg(test)]
pub(crate) trait FixRunner: Send + Sync {
    fn apply(&self, job_id: i64, plan: &Plan) -> BoxFut<'_, FixOutcome>;
    fn reconcile(&self, job_id: i64, plan: &Plan) -> BoxFut<'_, FixOutcome>;
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize)]
#[cfg(test)]
pub(crate) struct FixResult {
    pub job_id: i64,
    pub key: String,
    pub outcome: &'static str, // fixed_next_window | held
    pub reason: &'static str,
    pub audit_action: Option<&'static str>,
    pub audit_actor: Option<&'static str>,
}

/// Queue eligible plans once per key (`seen` persists across windows
/// in the caller; in-process dedupe uses the `PlanKey` set).
#[cfg(test)]
pub(crate) async fn queue_plans(
    queue: &dyn JobQueue,
    plans: &[Plan],
    seen: &mut BTreeSet<PlanKey>,
) -> Vec<(Plan, i64)> {
    let mut out = Vec::new();
    for p in plans {
        if !seen.contains(&p.key)
            && let Some(id) = queue.enqueue(p).await
        {
            seen.insert(p.key.clone());
            out.push((p.clone(), id));
        }
    }
    out
}

/// Execute queued fixes only inside the window, only when the current
/// revision still equals the planned revision, and only once per
/// uncertain write. Returns audit-ready results; the only audit row
/// is recorded by the caller on Verified (actor `scheduler`).
#[cfg(test)]
pub(crate) async fn run_window(
    runner: &dyn FixRunner,
    queued: &[(Plan, i64)],
    current_revision: &dyn Fn(i64, &str) -> i64,
    window: Window,
    now_ms: i64,
) -> Vec<FixResult> {
    let mut results = Vec::new();
    for (plan, job_id) in queued {
        let mut r = FixResult {
            job_id: *job_id,
            key: plan.key.as_str(),
            outcome: "held",
            reason: REASON,
            audit_action: None,
            audit_actor: None,
        };
        if !window.contains(now_ms) {
            results.push(r);
            continue;
        }
        if current_revision(plan.key.device_id, &plan.key.field) != plan.key.revision {
            results.push(r);
            continue; // newer standard invalidated this plan
        }
        match runner.apply(*job_id, plan).await {
            FixOutcome::Verified => {
                r.outcome = OUTCOME_FIXED;
                r.audit_action = Some(AUDIT_ACTION);
                r.audit_actor = Some(AUDIT_ACTOR);
            }
            FixOutcome::Uncertain => {
                if runner.reconcile(*job_id, plan).await == FixOutcome::Verified {
                    r.outcome = OUTCOME_FIXED;
                    r.audit_action = Some(AUDIT_ACTION);
                    r.audit_actor = Some(AUDIT_ACTOR);
                } // incomplete verification holds; never re-write
            }
            FixOutcome::Failed => {}
        }
        results.push(r);
    }
    results
}

#[cfg(test)]
mod tests;
