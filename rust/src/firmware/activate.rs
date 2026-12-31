//! Part 3: activation, reboot, reconnect and fresh verify for a staged attempt.
//!
//! Write boundary: `Staged -> Activating` (intent) commits before the
//! activation dispatch, and `Activating -> Rebooting` (intent) commits before
//! the reboot dispatch. Dispatch goes through the B5c executor contract
//! ([`ActivateDispatch`]); nothing here schedules a rollout, so firmware
//! rollout admission stays closed (that is B7d).
//!
//! Failure rules: a known dispatch failure after intent holds the job. A lost
//! activation reply reads staging state and the running version before any
//! retry, and only an explicit still-staged plus still-starting read-back
//! allows exactly one re-dispatch; anything else holds. A lost reboot reply
//! never re-dispatches the reboot: the job continues only if a fresh read
//! proves the target version is already running, otherwise it holds. After
//! reconnect, the running version is read again with fresh authentication;
//! a wrong model, a wrong version, a stale read, or an unreadable version
//! holds the job instead of succeeding.

use std::time::Duration;

use jiff::Timestamp;
use sqlx::SqlitePool;
use thiserror::Error;

use super::{
    attempt::{Attempt, AttemptError, State},
    stage::{DispatchReply, StagingState},
};

/// A post-reboot identity read must be observed within this age to count as
/// fresh authentication evidence, matching the eligibility read bound.
const FRESH_READ_MAX_AGE: Duration = Duration::from_mins(5);

#[derive(Debug, Error)]
pub(super) enum ActivateError {
    #[error("firmware attempt is not staged")]
    NotStaged,
    #[error("activation or reboot dispatch failed")]
    Dispatch,
    #[error("{0}")]
    Weather(&'static str),
    #[error("firmware attempt is held for recovery")]
    Held,
    #[error(transparent)]
    Attempt(#[from] AttemptError),
}

/// One authenticated running-version observation taken after reconnect.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum RunningVersion {
    Verified {
        model: String,
        version: String,
        observed_at: Timestamp,
    },
    /// No usable authenticated read: auth failed, trust pending, transport
    /// error, or the device never reconnected with a readable identity.
    Unreadable,
}

/// A failed post-update health check: the hold outcome and its audit detail.
#[derive(Debug)]
pub(super) struct HealthHold {
    pub outcome: &'static str,
    pub detail: serde_json::Value,
}

/// The B5c executor contract for activation, reboot and fresh verify.
/// Every dispatch method may only be called after the engine committed the
/// matching intent transition. `read_running_version_fresh` must perform a
/// new authenticated read (a fresh session, not a cached pre-reboot poll);
/// the engine rejects stale observations.
pub(super) trait ActivateDispatch {
    async fn dispatch_activation(&self, attempt: &Attempt) -> Result<DispatchReply, ActivateError>;
    async fn dispatch_reboot(&self, attempt: &Attempt) -> Result<DispatchReply, ActivateError>;
    async fn read_staging(&self, attempt: &Attempt) -> Result<StagingState, ActivateError>;
    async fn wait_reconnect(&self, attempt: &Attempt) -> Result<(), ActivateError>;
    async fn read_running_version_fresh(
        &self,
        attempt: &Attempt,
    ) -> Result<RunningVersion, ActivateError>;
    /// Read-only health checks after the target version is verified. Roles
    /// without checks return `Ok`.
    async fn verify_health(&self, attempt: &Attempt) -> Result<(), HealthHold>;
}

/// The version from a read-back only when it is a fresh authenticated read of
/// the attempt's own model.
fn verified_version<'a>(
    read: &'a RunningVersion,
    attempt: &Attempt,
    now: Timestamp,
) -> Option<&'a str> {
    let RunningVersion::Verified {
        model,
        version,
        observed_at,
    } = read
    else {
        return None;
    };
    let age = now.duration_since(*observed_at);
    if model != &attempt.model
        || age.is_negative()
        || age.as_secs() > FRESH_READ_MAX_AGE.as_secs().cast_signed()
    {
        return None;
    }
    Some(version.as_str())
}

async fn hold(
    db: &SqlitePool,
    attempt: &mut Attempt,
    outcome: &str,
) -> Result<ActivateError, AttemptError> {
    attempt.transition(db, State::Held, Some(outcome)).await?;
    Ok(ActivateError::Held)
}

fn activation_failure_reason(error: &ActivateError) -> &'static str {
    match error {
        ActivateError::Weather(reason) => reason,
        _ => "activate_failed",
    }
}

async fn dispatch_activation<D: ActivateDispatch>(
    db: &SqlitePool,
    attempt: &mut Attempt,
    dispatch: &D,
) -> Result<(), ActivateError> {
    attempt
        .transition(db, State::Activating, Some("activate_intent"))
        .await?;
    match dispatch.dispatch_activation(attempt).await {
        Ok(DispatchReply::Accepted) => {}
        Ok(DispatchReply::LostReply) => {
            let staging = dispatch.read_staging(attempt).await;
            let running = dispatch
                .read_running_version_fresh(attempt)
                .await
                .unwrap_or(RunningVersion::Unreadable);
            let observed_at = Timestamp::now();
            let not_landed = matches!(staging, Ok(StagingState::Staged))
                && verified_version(&running, attempt, observed_at)
                    == Some(attempt.starting_version.as_str());
            if !not_landed {
                return Err(hold(db, attempt, "activate_reply_lost").await?);
            }
            match dispatch.dispatch_activation(attempt).await {
                Ok(DispatchReply::Accepted) => {}
                Ok(DispatchReply::LostReply) => {
                    return Err(hold(db, attempt, "activate_reply_lost").await?);
                }
                Err(error) => {
                    return Err(hold(db, attempt, activation_failure_reason(&error)).await?);
                }
            }
        }
        Err(error) => return Err(hold(db, attempt, activation_failure_reason(&error)).await?),
    }
    Ok(())
}

async fn dispatch_reboot<D: ActivateDispatch>(
    db: &SqlitePool,
    attempt: &mut Attempt,
    dispatch: &D,
) -> Result<(), ActivateError> {
    attempt
        .transition(db, State::Rebooting, Some("reboot_intent"))
        .await?;
    match dispatch.dispatch_reboot(attempt).await {
        Ok(DispatchReply::Accepted) => {}
        Ok(DispatchReply::LostReply) => {
            let _staging = dispatch.read_staging(attempt).await;
            let running = dispatch
                .read_running_version_fresh(attempt)
                .await
                .unwrap_or(RunningVersion::Unreadable);
            let observed_at = Timestamp::now();
            if verified_version(&running, attempt, observed_at)
                != Some(attempt.target_version.as_str())
            {
                return Err(hold(db, attempt, "reboot_reply_lost").await?);
            }
        }
        Err(_) => return Err(hold(db, attempt, "reboot_failed").await?),
    }
    Ok(())
}

/// Activate one staged attempt through reboot and reconnect, then verify the
/// running version with a fresh authenticated read.
pub(super) async fn activate_attempt<D: ActivateDispatch>(
    db: &SqlitePool,
    attempt: &mut Attempt,
    _now: Timestamp,
    dispatch: &D,
) -> Result<(), ActivateError> {
    if attempt.state != State::Staged {
        return Err(ActivateError::NotStaged);
    }
    dispatch_activation(db, attempt, dispatch).await?;
    dispatch_reboot(db, attempt, dispatch).await?;
    attempt
        .transition(db, State::Reconnecting, Some("reconnecting"))
        .await?;
    if dispatch.wait_reconnect(attempt).await.is_err() {
        return Err(hold(db, attempt, "reconnect_failed").await?);
    }
    attempt
        .transition(db, State::Verifying, Some("verifying"))
        .await?;
    // Verify with fresh authentication, never a cached pre-reboot read.
    let running = dispatch
        .read_running_version_fresh(attempt)
        .await
        .unwrap_or(RunningVersion::Unreadable);
    let observed_at = Timestamp::now();
    match verified_version(&running, attempt, observed_at) {
        Some(version) if version == attempt.target_version.as_str() => {
            // The target version alone does not pass a role with health checks.
            if let Err(health) = dispatch.verify_health(attempt).await {
                tracing::warn!(
                    attempt_id = attempt.id,
                    device_id = attempt.device_id,
                    outcome = health.outcome,
                    "firmware post-update health failed"
                );
                return Err(hold_with_detail(db, attempt, health.outcome, &health.detail).await?);
            }
            attempt
                .transition(db, State::Succeeded, Some("verified"))
                .await?;
            Ok(())
        }
        observed => Err(hold_version(db, attempt, observed).await?),
    }
}

async fn hold_version(
    db: &SqlitePool,
    attempt: &mut Attempt,
    observed_version: Option<&str>,
) -> Result<ActivateError, AttemptError> {
    let outcome = if observed_version.is_some() {
        "version_mismatch"
    } else {
        "version_unreadable"
    };
    tracing::warn!(
        attempt_id = attempt.id,
        device_id = attempt.device_id,
        outcome,
        observed_version = observed_version.unwrap_or("unreadable"),
        target_version = %attempt.target_version,
        "firmware verification failed"
    );
    let mut tx = db.begin_with("BEGIN IMMEDIATE").await?;
    sqlx::query(
        "INSERT INTO audit_events(actor,request_id,action,target,detail_json)
         VALUES ('system','firmware-attempt-' || ?1,'firmware.attempt.' || ?2,?1,
                 json_object('observed_version',?3,'target_version',?4))",
    )
    .bind(attempt.id)
    .bind(outcome)
    .bind(observed_version)
    .bind(&attempt.target_version)
    .execute(&mut *tx)
    .await?;
    attempt
        .transition(&mut *tx, State::Held, Some(outcome))
        .await?;
    tx.commit().await?;
    Ok(ActivateError::Held)
}

/// Hold the attempt and record the audit detail in the same transaction.
pub(super) async fn hold_with_detail(
    db: &SqlitePool,
    attempt: &mut Attempt,
    outcome: &str,
    detail: &serde_json::Value,
) -> Result<ActivateError, AttemptError> {
    let mut tx = db.begin_with("BEGIN IMMEDIATE").await?;
    sqlx::query(
        "INSERT INTO audit_events(actor,request_id,action,target,detail_json)
         VALUES ('system','firmware-attempt-' || ?1,'firmware.attempt.' || ?2,?1,?3)",
    )
    .bind(attempt.id)
    .bind(outcome)
    .bind(detail.to_string())
    .execute(&mut *tx)
    .await?;
    attempt
        .transition(&mut *tx, State::Held, Some(outcome))
        .await?;
    tx.commit().await?;
    Ok(ActivateError::Held)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{collections::VecDeque, sync::Mutex};

    const STARTING: &str = "1.12.3.55002";
    const TARGET: &str = "1.15.1.55177";

    fn running(version: &str) -> RunningVersion {
        RunningVersion::Verified {
            model: "TNA-301".into(),
            version: version.into(),
            observed_at: Timestamp::now(),
        }
    }

    struct Fake {
        calls: Mutex<Vec<&'static str>>,
        activations: Mutex<VecDeque<Result<DispatchReply, ActivateError>>>,
        reboot: DispatchReply,
        staging: StagingState,
        versions: Mutex<VecDeque<RunningVersion>>,
        reconnect_fails: bool,
        db: Mutex<Option<SqlitePool>>,
        dispatch_states: Mutex<Vec<String>>,
        refresh_observation: bool,
        health: Mutex<Option<HealthHold>>,
    }

    impl Fake {
        fn new(activations: Vec<DispatchReply>, version: RunningVersion) -> Self {
            Self {
                calls: Mutex::new(Vec::new()),
                activations: Mutex::new(activations.into_iter().map(Ok).collect()),
                reboot: DispatchReply::Accepted,
                staging: StagingState::Staged,
                versions: Mutex::new([version].into_iter().collect()),
                reconnect_fails: false,
                db: Mutex::new(None),
                dispatch_states: Mutex::new(Vec::new()),
                refresh_observation: false,
                health: Mutex::new(None),
            }
        }
        fn with_versions(activations: Vec<DispatchReply>, versions: Vec<RunningVersion>) -> Self {
            let mut fake = Self::new(activations, RunningVersion::Unreadable);
            fake.versions = Mutex::new(versions.into_iter().collect());
            fake
        }
        fn calls(&self) -> Vec<&'static str> {
            self.calls
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .clone()
        }
        fn count(&self, name: &str) -> usize {
            self.calls().iter().filter(|call| **call == name).count()
        }
        fn push(&self, name: &'static str) {
            self.calls
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .push(name);
        }
        fn observe_db(&self, db: SqlitePool) {
            *self
                .db
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(db);
        }
        async fn record_dispatch_state(&self, attempt: &Attempt) {
            let db = self
                .db
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .clone();
            if let Some(db) = db {
                let state: String =
                    sqlx::query_scalar("SELECT state FROM firmware_attempts WHERE id=?")
                        .bind(attempt.id)
                        .fetch_one(&db)
                        .await
                        .expect("durable attempt state");
                self.dispatch_states
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .push(state);
            }
        }
    }

    impl ActivateDispatch for Fake {
        async fn dispatch_activation(&self, a: &Attempt) -> Result<DispatchReply, ActivateError> {
            self.record_dispatch_state(a).await;
            self.push("dispatch_activation");
            tokio::task::yield_now().await;
            self.activations
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .pop_front()
                .unwrap_or(Err(ActivateError::Dispatch))
        }
        async fn dispatch_reboot(&self, a: &Attempt) -> Result<DispatchReply, ActivateError> {
            self.record_dispatch_state(a).await;
            self.push("dispatch_reboot");
            tokio::task::yield_now().await;
            Ok(self.reboot.clone())
        }
        async fn read_staging(&self, _a: &Attempt) -> Result<StagingState, ActivateError> {
            self.push("read_staging");
            tokio::task::yield_now().await;
            Ok(self.staging.clone())
        }
        async fn wait_reconnect(&self, _a: &Attempt) -> Result<(), ActivateError> {
            self.push("wait_reconnect");
            tokio::task::yield_now().await;
            if self.reconnect_fails {
                Err(ActivateError::Dispatch)
            } else {
                Ok(())
            }
        }
        async fn read_running_version_fresh(
            &self,
            _a: &Attempt,
        ) -> Result<RunningVersion, ActivateError> {
            self.push("read_running");
            tokio::task::yield_now().await;
            let mut version = self
                .versions
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .pop_front()
                .unwrap_or(RunningVersion::Unreadable);
            if self.refresh_observation
                && let RunningVersion::Verified { observed_at, .. } = &mut version
            {
                *observed_at = Timestamp::now();
            }
            Ok(version)
        }
        async fn verify_health(&self, _a: &Attempt) -> Result<(), HealthHold> {
            tokio::task::yield_now().await;
            self.health
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .take()
                .map_or(Ok(()), Err)
        }
    }

    async fn setup(state: &str) -> (SqlitePool, Attempt) {
        let db = SqlitePool::connect("sqlite::memory:").await.expect("db");
        sqlx::query("CREATE TABLE firmware_attempts (id INTEGER PRIMARY KEY, device_id INTEGER NOT NULL, artifact_sha256 TEXT NOT NULL, model TEXT NOT NULL, starting_version TEXT NOT NULL, target_version TEXT NOT NULL, state TEXT NOT NULL, outcome TEXT, created_at TEXT NOT NULL DEFAULT '', updated_at TEXT NOT NULL DEFAULT '')")
            .execute(&db).await.expect("attempts");
        sqlx::raw_sql(include_str!("../../migrations/0002_auth.sql"))
            .execute(&db)
            .await
            .expect("audit schema");
        sqlx::query("INSERT INTO firmware_attempts (device_id, artifact_sha256, model, starting_version, target_version, state) VALUES (1, 'abc', 'TNA-301', ?, ?, ?)")
            .bind(STARTING).bind(TARGET).bind(state).execute(&db).await.expect("attempt row");
        (db.clone(), Attempt::load(&db, 1).await.expect("load"))
    }

    async fn state_and_outcome(db: &SqlitePool) -> (State, Option<String>) {
        let attempt = Attempt::load(db, 1).await.expect("load");
        (attempt.state, outcome_of(db).await)
    }
    async fn outcome_of(db: &SqlitePool) -> Option<String> {
        sqlx::query_scalar("SELECT outcome FROM firmware_attempts WHERE id=1")
            .fetch_one(db)
            .await
            .expect("outcome")
    }

    #[tokio::test]
    async fn verified_after_activation_reboot_and_reconnect() {
        let (db, mut attempt) = setup("staged").await;
        let activation_started = Timestamp::now();
        let mut fake = Fake::new(vec![DispatchReply::Accepted], running(TARGET));
        fake.observe_db(db.clone());
        fake.refresh_observation = true;
        activate_attempt(&db, &mut attempt, activation_started, &fake)
            .await
            .expect("activate");
        assert_eq!(
            state_and_outcome(&db).await,
            (State::Succeeded, Some("verified".into()))
        );
        assert_eq!(
            fake.dispatch_states.lock().unwrap().as_slice(),
            ["activating", "rebooting"]
        );
        assert!(Timestamp::now() > activation_started);
        assert_eq!(
            fake.calls(),
            [
                "dispatch_activation",
                "dispatch_reboot",
                "wait_reconnect",
                "read_running"
            ]
        );
    }

    #[tokio::test]
    async fn target_version_with_failed_health_holds_with_audit() {
        let (db, mut attempt) = setup("staged").await;
        let mut fake = Fake::new(vec![DispatchReply::Accepted], running(TARGET));
        fake.refresh_observation = true;
        *fake.health.lock().unwrap() = Some(HealthHold {
            outcome: "switch_traffic_failed",
            detail: serde_json::json!({"idle_ports": ["eth1"]}),
        });
        let err = activate_attempt(&db, &mut attempt, Timestamp::now(), &fake).await;
        assert!(matches!(err, Err(ActivateError::Held)));
        assert_eq!(
            state_and_outcome(&db).await,
            (State::Held, Some("switch_traffic_failed".into()))
        );
        let detail: String = sqlx::query_scalar(
            "SELECT detail_json FROM audit_events WHERE action='firmware.attempt.switch_traffic_failed'",
        )
        .fetch_one(&db)
        .await
        .unwrap();
        assert_eq!(detail, r#"{"idle_ports":["eth1"]}"#);
    }

    #[tokio::test]
    async fn wrong_version_held() {
        let (db, mut attempt) = setup("staged").await;
        let fake = Fake::new(vec![DispatchReply::Accepted], running(STARTING));
        let err = activate_attempt(&db, &mut attempt, Timestamp::now(), &fake).await;
        assert!(matches!(err, Err(ActivateError::Held)));
        assert_eq!(
            state_and_outcome(&db).await,
            (State::Held, Some("version_mismatch".into()))
        );
        let observed: (Option<String>, String) = sqlx::query_as(
            "SELECT json_extract(detail_json,'$.observed_version'),
                    json_extract(detail_json,'$.target_version')
             FROM audit_events WHERE action='firmware.attempt.version_mismatch' AND target='1'",
        )
        .fetch_one(&db)
        .await
        .unwrap();
        assert_eq!(
            (observed.0.as_deref(), observed.1.as_str()),
            (Some(STARTING), TARGET)
        );
    }

    #[tokio::test]
    async fn unreadable_version_held() {
        let (db, mut attempt) = setup("staged").await;
        let fake = Fake::new(vec![DispatchReply::Accepted], RunningVersion::Unreadable);
        let err = activate_attempt(&db, &mut attempt, Timestamp::now(), &fake).await;
        assert!(matches!(err, Err(ActivateError::Held)));
        assert_eq!(
            state_and_outcome(&db).await,
            (State::Held, Some("version_unreadable".into()))
        );
        let observed: (Option<String>, String) = sqlx::query_as(
            "SELECT json_extract(detail_json,'$.observed_version'),
                    json_extract(detail_json,'$.target_version')
             FROM audit_events WHERE action='firmware.attempt.version_unreadable' AND target='1'",
        )
        .fetch_one(&db)
        .await
        .unwrap();
        assert_eq!((observed.0.as_deref(), observed.1.as_str()), (None, TARGET));
    }

    #[tokio::test]
    async fn stale_version_held() {
        let (db, mut attempt) = setup("staged").await;
        let old: Timestamp = "2000-01-01T00:00:00Z".parse().expect("timestamp");
        let fake = Fake::new(
            vec![DispatchReply::Accepted],
            RunningVersion::Verified {
                model: "TNA-301".into(),
                version: TARGET.into(),
                observed_at: old,
            },
        );
        let err = activate_attempt(&db, &mut attempt, Timestamp::now(), &fake).await;
        assert!(matches!(err, Err(ActivateError::Held)));
        assert_eq!(state_and_outcome(&db).await.0, State::Held);
    }

    #[tokio::test]
    async fn lost_reply_reads_state_before_retry() {
        let (db, mut attempt) = setup("staged").await;
        let fake = Fake::with_versions(
            vec![DispatchReply::LostReply, DispatchReply::Accepted],
            vec![running(STARTING), running(TARGET)],
        );
        activate_attempt(&db, &mut attempt, Timestamp::now(), &fake)
            .await
            .expect("activate");
        assert_eq!(
            fake.calls(),
            [
                "dispatch_activation",
                "read_staging",
                "read_running",
                "dispatch_activation",
                "dispatch_reboot",
                "wait_reconnect",
                "read_running",
            ]
        );
        assert_eq!(state_and_outcome(&db).await.0, State::Succeeded);
    }

    #[tokio::test]
    async fn no_second_reboot_after_uncertain_one() {
        let (db, mut attempt) = setup("staged").await;
        let mut fake = Fake::new(vec![DispatchReply::Accepted], running(STARTING));
        fake.reboot = DispatchReply::LostReply;
        let err = activate_attempt(&db, &mut attempt, Timestamp::now(), &fake).await;
        assert!(matches!(err, Err(ActivateError::Held)));
        assert_eq!(fake.count("dispatch_reboot"), 1);
        assert_eq!(
            state_and_outcome(&db).await,
            (State::Held, Some("reboot_reply_lost".into()))
        );
    }

    #[tokio::test]
    async fn lost_reboot_proven_by_readback_needs_no_second_reboot() {
        let (db, mut attempt) = setup("staged").await;
        let mut fake = Fake::with_versions(
            vec![DispatchReply::Accepted],
            vec![running(TARGET), running(TARGET)],
        );
        fake.reboot = DispatchReply::LostReply;
        activate_attempt(&db, &mut attempt, Timestamp::now(), &fake)
            .await
            .expect("activate");
        assert_eq!(fake.count("dispatch_reboot"), 1);
        assert_eq!(state_and_outcome(&db).await.0, State::Succeeded);
    }

    #[tokio::test]
    async fn not_staged_never_dispatches() {
        let (db, mut attempt) = setup("eligible").await;
        let fake = Fake::new(vec![DispatchReply::Accepted], running(TARGET));
        let err = activate_attempt(&db, &mut attempt, Timestamp::now(), &fake).await;
        assert!(matches!(err, Err(ActivateError::NotStaged)));
        assert_eq!(fake.calls(), Vec::<&str>::new());
    }
}
