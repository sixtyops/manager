// used by B8i client isolation slice
#![cfg_attr(not(test), allow(dead_code))]

//! Client isolation, applied only where capability is proven.
//!
//! This module assesses capability and builds the smallest vendor patch.
//! The caller must persist intent and dispatch through the staged runner
//! and common executor. There is no vendor adapter or bench-proven
//! combination yet, so production assessment always holds.

use std::{future::Future, pin::Pin};

use sqlx::SqlitePool;

use crate::config_jobs::{
    health::{GateConfig, GateInput, StageKind},
    runner::{self, ReconcileOutcome, RunnerOutcome, StageExecutor, WriteOutcome},
};

type BoxFut<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

/// Wire field name reported by preview and trace events.
pub(crate) const FIELD: &str = "client_isolation";
/// Firmware observations older than this are stale and hold the target.
pub(crate) const MAX_FIRMWARE_AGE_MS: i64 = 180_000;

/// One proven vendor, model, firmware and apply-method combination.
/// An entry may be added only with bench evidence for that exact
/// combination; the adapter id names the vendor-local patch builder.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) struct Proven {
    pub(crate) vendor: &'static str,
    pub(crate) model: &'static str,
    pub(crate) firmware: &'static str,
    pub(crate) apply_method: &'static str,
    pub(crate) adapter_id: &'static str,
    /// Vendor-local field the adapter patches to the desired value.
    pub(crate) vendor_field: &'static str,
}

/// Proven combinations. Empty until bench evidence proves one, so every
/// production target currently holds with zero writes (fail closed).
pub(crate) const PROVEN: &[Proven] = &[];

/// The exact observed target presented for assessment.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) struct TargetKey<'a> {
    pub(crate) target_id: i64,
    pub(crate) vendor: &'a str,
    pub(crate) model: &'a str,
    pub(crate) apply_method: &'a str,
    pub(crate) firmware: Option<&'a str>,
    pub(crate) firmware_observed_at_ms: Option<i64>,
}

/// Why a target cannot be assessed as eligible.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum Gap {
    MissingFirmware,
    MissingObservationTime,
    StaleFirmware,
    UnprovenCombination,
}

/// Assess one target against the proven table. Exact vendor, model,
/// firmware and apply-method match on fresh firmware is required.
pub(crate) fn assess<'a>(
    key: &TargetKey<'a>,
    table: &'a [Proven],
    now_ms: i64,
) -> Result<&'a Proven, Gap> {
    let firmware = key
        .firmware
        .filter(|value| !value.is_empty())
        .ok_or(Gap::MissingFirmware)?;
    let observed = key
        .firmware_observed_at_ms
        .ok_or(Gap::MissingObservationTime)?;
    if observed > now_ms || now_ms - observed > MAX_FIRMWARE_AGE_MS {
        return Err(Gap::StaleFirmware);
    }
    table
        .iter()
        .find(|entry| {
            entry.vendor == key.vendor
                && entry.model == key.model
                && entry.firmware == firmware
                && entry.apply_method == key.apply_method
        })
        .ok_or(Gap::UnprovenCombination)
}

/// Preview view: always lists `client_isolation`; a gap is reported
/// instead of eligibility for an unproven combination.
pub(crate) fn preview(key: &TargetKey<'_>, table: &[Proven], now_ms: i64) -> Preview {
    Preview {
        field: FIELD,
        gap: assess(key, table, now_ms).err(),
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) struct Preview {
    pub(crate) field: &'static str,
    pub(crate) gap: Option<Gap>,
}

impl Preview {
    pub(crate) const fn eligible(self) -> bool {
        self.gap.is_none()
    }
}

/// Smallest vendor-local patch: set one proven vendor field.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) struct WritePlan {
    pub(crate) adapter_id: &'static str,
    pub(crate) vendor_field: &'static str,
    pub(crate) desired: bool,
}

impl Proven {
    pub(crate) const fn plan(self, desired: bool) -> WritePlan {
        WritePlan {
            adapter_id: self.adapter_id,
            vendor_field: self.vendor_field,
            desired,
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum ApplyOutcome {
    Held(Gap),
    DryRun(WritePlan),
    Staged(RunnerOutcome),
}

pub(crate) trait ClientIsolationExecutor: Send + Sync {
    fn outstanding_apply_attempt(&self, job_id: i64) -> BoxFut<'_, Option<i64>>;
    fn outstanding_rollback_attempt(&self, job_id: i64) -> BoxFut<'_, Option<i64>>;
    fn apply_isolation(
        &self,
        job_id: i64,
        targets: &[i64],
        plan: WritePlan,
    ) -> BoxFut<'_, WriteOutcome>;
    fn rollback(
        &self,
        job_id: i64,
        targets: &[i64],
        snapshot_ref: Option<&str>,
    ) -> BoxFut<'_, WriteOutcome>;
    fn reconcile(&self, job_id: i64, attempt_id: i64) -> BoxFut<'_, ReconcileOutcome>;
}

struct PlannedExecutor<'a> {
    executor: &'a dyn ClientIsolationExecutor,
    plan: WritePlan,
}

impl StageExecutor for PlannedExecutor<'_> {
    fn outstanding_apply_attempt(&self, job_id: i64) -> BoxFut<'_, Option<i64>> {
        self.executor.outstanding_apply_attempt(job_id)
    }

    fn outstanding_rollback_attempt(&self, job_id: i64) -> BoxFut<'_, Option<i64>> {
        self.executor.outstanding_rollback_attempt(job_id)
    }

    fn apply(&self, job_id: i64, targets: &[i64]) -> BoxFut<'_, WriteOutcome> {
        self.executor.apply_isolation(job_id, targets, self.plan)
    }

    fn rollback(
        &self,
        job_id: i64,
        targets: &[i64],
        snapshot_ref: Option<&str>,
    ) -> BoxFut<'_, WriteOutcome> {
        self.executor.rollback(job_id, targets, snapshot_ref)
    }

    fn reconcile(&self, job_id: i64, attempt_id: i64) -> BoxFut<'_, ReconcileOutcome> {
        self.executor.reconcile(job_id, attempt_id)
    }
}

#[expect(
    clippy::too_many_arguments,
    reason = "Keep the proven target, stage evidence, and executor explicit at dispatch"
)]
pub(crate) async fn apply(
    pool: &SqlitePool,
    executor: &dyn ClientIsolationExecutor,
    config: &GateConfig,
    key: &TargetKey<'_>,
    table: &[Proven],
    now_ms: i64,
    desired: bool,
    dry_run: bool,
    kind: StageKind,
    job_id: i64,
    targets: &[i64],
    preflight: GateInput,
    postflight: GateInput,
) -> Result<ApplyOutcome, runner::Error> {
    let proven = match assess(key, table, now_ms) {
        Ok(proven) if targets == [key.target_id] => proven,
        Ok(_) => return Ok(ApplyOutcome::Held(Gap::UnprovenCombination)),
        Err(gap) => return Ok(ApplyOutcome::Held(gap)),
    };
    let plan = proven.plan(desired);
    if dry_run {
        return Ok(ApplyOutcome::DryRun(plan));
    }
    let staged_executor = PlannedExecutor { executor, plan };
    let outcome = runner::apply_stage(
        pool,
        &staged_executor,
        config,
        runner::stage_request(kind, job_id, targets, preflight, postflight),
    )
    .await?;
    Ok(ApplyOutcome::Staged(outcome))
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum IsolationState {
    Eligible,
    Approved,
    Applied,
    Verified,
    Held,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum IsolationEvent {
    Approve,
    WriteAccepted,
    ReadbackProvenEqual,
    Hold,
}

pub(crate) const fn transition(
    state: IsolationState,
    event: IsolationEvent,
) -> Option<IsolationState> {
    use IsolationEvent::{Approve, Hold, ReadbackProvenEqual, WriteAccepted};
    use IsolationState::{Applied, Approved, Eligible, Held, Verified};
    match (state, event) {
        (Verified | Held, _) => None,
        (_, Hold) => Some(Held),
        (Eligible, Approve) => Some(Approved),
        (Approved, WriteAccepted) => Some(Applied),
        (Applied | Approved, ReadbackProvenEqual) => Some(Verified),
        _ => None,
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum ClientIsolationRetryDecision {
    AlreadyVerified,
    RetryAllowed,
    HoldMissingReadback,
}

pub(crate) const fn retry_decision(
    desired: bool,
    readback: Option<bool>,
) -> ClientIsolationRetryDecision {
    match readback {
        None => ClientIsolationRetryDecision::HoldMissingReadback,
        Some(observed) if observed == desired => ClientIsolationRetryDecision::AlreadyVerified,
        Some(_) => ClientIsolationRetryDecision::RetryAllowed,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config_jobs::health::{
        ApprovedSignalMcs, Evidence, EvidenceSource, GateInput, Roster, SignalMcs, Stamped,
    };
    use std::sync::Mutex;

    const NOW: i64 = 1_000_000;
    const TABLE: &[Proven] = &[Proven {
        vendor: "fixture-vendor",
        model: "fixture-model",
        firmware: "1.0",
        apply_method: "read-modify-write",
        adapter_id: "fixture-adapter",
        vendor_field: "fixture_isolation",
    }];

    fn key() -> TargetKey<'static> {
        TargetKey {
            target_id: 7,
            vendor: "fixture-vendor",
            model: "fixture-model",
            apply_method: "read-modify-write",
            firmware: Some("1.0"),
            firmware_observed_at_ms: Some(NOW - 1_000),
        }
    }

    #[derive(Default)]
    struct FakeExecutor {
        writes: Mutex<Vec<(i64, Vec<i64>, WritePlan)>>,
    }

    impl ClientIsolationExecutor for FakeExecutor {
        fn outstanding_apply_attempt(&self, _job_id: i64) -> BoxFut<'_, Option<i64>> {
            Box::pin(async { None })
        }

        fn outstanding_rollback_attempt(&self, _job_id: i64) -> BoxFut<'_, Option<i64>> {
            Box::pin(async { None })
        }

        fn apply_isolation(
            &self,
            job_id: i64,
            targets: &[i64],
            plan: WritePlan,
        ) -> BoxFut<'_, WriteOutcome> {
            self.writes
                .lock()
                .unwrap()
                .push((job_id, targets.to_vec(), plan));
            Box::pin(async { WriteOutcome::Verified { attempt_id: 201 } })
        }

        fn rollback(
            &self,
            _job_id: i64,
            _targets: &[i64],
            _snapshot_ref: Option<&str>,
        ) -> BoxFut<'_, WriteOutcome> {
            Box::pin(async { WriteOutcome::Failed { attempt_id: 202 } })
        }

        fn reconcile(&self, _job_id: i64, attempt_id: i64) -> BoxFut<'_, ReconcileOutcome> {
            Box::pin(async move { ReconcileOutcome::StillUnknown { attempt_id } })
        }
    }

    const START: i64 = 900_000;

    fn passing_input() -> GateInput {
        let now = START + 1_000;
        GateInput {
            now_ms: now,
            stage_started_at_ms: START,
            evidence: vec![
                Evidence::Upstream(Stamped {
                    source: EvidenceSource::UpstreamProbe,
                    observed_at_ms: now,
                    value: true,
                }),
                Evidence::ManagementReadback(Stamped {
                    source: EvidenceSource::ExecutorReadback,
                    observed_at_ms: now,
                    value: true,
                }),
                Evidence::CpeRoster(Stamped {
                    source: EvidenceSource::RosterObservation,
                    observed_at_ms: now,
                    value: Roster {
                        expected: vec!["fixture-cpe".into()],
                        returned: vec!["fixture-cpe".into()],
                        completed_at_ms: Some(now),
                    },
                }),
                Evidence::SignalMcs(Stamped {
                    source: EvidenceSource::SignalMcs("fixture-poll".into()),
                    observed_at_ms: now,
                    value: SignalMcs {
                        signal_dbm: -60,
                        mcs: 9,
                    },
                }),
            ],
        }
    }

    fn gate_config() -> GateConfig {
        GateConfig {
            signal_mcs: Some(ApprovedSignalMcs {
                source_id: "fixture-poll".into(),
                min_signal_dbm: -70,
                min_mcs: 5,
            }),
            ..GateConfig::default()
        }
    }

    async fn database() -> SqlitePool {
        let pool = sqlx::sqlite::SqlitePoolOptions::new()
            .max_connections(1)
            .connect("sqlite::memory:")
            .await
            .unwrap();
        sqlx::migrate!().run(&pool).await.unwrap();
        sqlx::raw_sql("INSERT INTO sites (id, name) VALUES (1, 'test'); INSERT INTO queue_jobs VALUES (1, 'k', '1', 'queued', 1, 1); INSERT INTO config_job_admission (job_id, actor_id, actor, request_id, intent_digest, intent_json, target_ids) VALUES (1, 1, 'test', 'r1', X'01', '{}', '[7]');")
            .execute(&pool)
            .await
            .unwrap();
        crate::config_jobs::stages::create(&pool, 1, "[7]", Some("fixture-snapshot"))
            .await
            .unwrap();
        pool
    }

    async fn staged_apply(dry_run: bool, fake: &FakeExecutor) -> ApplyOutcome {
        let pool = database().await;
        apply(
            &pool,
            fake,
            &gate_config(),
            &key(),
            TABLE,
            NOW,
            true,
            dry_run,
            StageKind::Ap,
            1,
            &[7],
            passing_input(),
            passing_input(),
        )
        .await
        .unwrap()
    }

    #[tokio::test]
    async fn approved_change_stages_one_write_through_the_executor() {
        let fake = FakeExecutor::default();
        let outcome = staged_apply(false, &fake).await;
        assert_eq!(outcome, ApplyOutcome::Staged(RunnerOutcome::Passed));
        assert_eq!(
            *fake.writes.lock().unwrap(),
            vec![(
                1,
                vec![7],
                WritePlan {
                    adapter_id: "fixture-adapter",
                    vendor_field: "fixture_isolation",
                    desired: true,
                },
            )]
        );
    }

    #[tokio::test]
    async fn dry_run_stages_no_write() {
        let fake = FakeExecutor::default();
        let outcome = staged_apply(true, &fake).await;
        assert!(matches!(outcome, ApplyOutcome::DryRun(_)));
        assert!(fake.writes.lock().unwrap().is_empty());
    }

    #[test]
    fn production_table_has_no_unbenchmarked_combinations() {
        assert_eq!(PROVEN, []);
        assert_eq!(assess(&key(), PROVEN, NOW), Err(Gap::UnprovenCombination));
    }

    #[test]
    fn preview_lists_field_and_gap_for_unproven_model() {
        let mut k = key();
        k.model = "other-model";
        let p = preview(&k, TABLE, NOW);
        assert_eq!(p.field, "client_isolation");
        assert_eq!(p.gap, Some(Gap::UnprovenCombination));
        assert!(!p.eligible());
    }

    #[test]
    fn missing_or_stale_firmware_cannot_be_assessed() {
        for (k, reason) in [
            (
                TargetKey {
                    firmware: None,
                    ..key()
                },
                Gap::MissingFirmware,
            ),
            (
                TargetKey {
                    firmware_observed_at_ms: None,
                    ..key()
                },
                Gap::MissingObservationTime,
            ),
            (
                TargetKey {
                    firmware_observed_at_ms: Some(NOW - MAX_FIRMWARE_AGE_MS - 1),
                    ..key()
                },
                Gap::StaleFirmware,
            ),
        ] {
            assert_eq!(assess(&k, TABLE, NOW), Err(reason));
        }
    }

    #[test]
    fn proven_combination_builds_only_the_named_vendor_patch() {
        let proven = assess(&key(), TABLE, NOW).expect("fixture is proven");
        assert_eq!(
            proven.plan(true),
            WritePlan {
                adapter_id: "fixture-adapter",
                vendor_field: "fixture_isolation",
                desired: true,
            }
        );
    }

    #[test]
    fn invalid_transitions_fail_closed() {
        use IsolationEvent::*;
        use IsolationState::*;
        assert_eq!(transition(Eligible, Approve), Some(Approved));
        assert_eq!(transition(Approved, WriteAccepted), Some(Applied));
        assert_eq!(transition(Applied, ReadbackProvenEqual), Some(Verified));
        assert_eq!(transition(Eligible, WriteAccepted), None);
        assert_eq!(transition(Verified, Hold), None);
        assert_eq!(transition(Held, Approve), None);
    }

    #[test]
    fn retry_decision_covers_all_decisions_for_both_desired_values() {
        for desired in [false, true] {
            assert_eq!(
                retry_decision(desired, Some(desired)),
                ClientIsolationRetryDecision::AlreadyVerified
            );
            assert_eq!(
                retry_decision(desired, Some(!desired)),
                ClientIsolationRetryDecision::RetryAllowed
            );
            assert_eq!(
                retry_decision(desired, None),
                ClientIsolationRetryDecision::HoldMissingReadback
            );
        }
    }
}
