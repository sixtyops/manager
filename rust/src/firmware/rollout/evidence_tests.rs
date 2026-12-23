//! Halt evidence commits with each state change and survives later changes.

use super::{
    batch::{WaveCandidate, claim_wave, record_wave_result},
    present::{HaltEvidence, halt_evidence, view, view_with_evidence},
};
use super::{
    tests::{attempt, evidence, pool, started_rollout, target},
    *,
};
use persistence::create;
use std::collections::HashSet;

async fn rows(db: &SqlitePool, id: i64) -> Vec<HaltEvidence> {
    let mut conn = db.acquire().await.unwrap();
    halt_evidence(&mut conn, id, false).await.unwrap()
}

type Row<'a> = (&'a str, Option<i64>, Option<i64>, Option<&'a str>);

/// Event, claim, device and reason for each row in commit order.
fn summary(rows: &[HaltEvidence]) -> Vec<Row<'_>> {
    rows.iter()
        .map(|row| {
            (
                row.event.as_str(),
                row.claim_id,
                row.device_id,
                row.reason.as_deref(),
            )
        })
        .collect()
}

async fn link(db: &SqlitePool, id: i64, device_id: i64, attempt_id: i64) {
    sqlx::query(
        "UPDATE firmware_rollout_devices SET attempt_id=? WHERE rollout_id=? AND device_id=?",
    )
    .bind(attempt_id)
    .bind(id)
    .bind(device_id)
    .execute(db)
    .await
    .unwrap();
}

async fn member(db: &SqlitePool, id: i64, device_id: i64) -> (String, Option<i64>, Option<String>) {
    sqlx::query_as(
        "SELECT status, attempt_id, result_reason FROM firmware_rollout_devices
         WHERE rollout_id=? AND device_id=?",
    )
    .bind(id)
    .bind(device_id)
    .fetch_one(db)
    .await
    .unwrap()
}

async fn last_phase(db: &SqlitePool, attempt_id: i64) -> Option<String> {
    sqlx::query_scalar("SELECT last_phase FROM firmware_attempts WHERE id=?")
        .bind(attempt_id)
        .fetch_one(db)
        .await
        .unwrap()
}

/// Claim one three-site wave.
async fn claimed_wave(db: &SqlitePool) -> i64 {
    let targets = vec![
        target(1, 1, Kind::Cpe, "192.0.2.1"),
        target(2, 2, Kind::Cpe, "192.0.2.2"),
        target(3, 3, Kind::Cpe, "192.0.2.3"),
    ];
    let candidates: Vec<WaveCandidate> = targets
        .iter()
        .map(|target| WaveCandidate {
            device_id: target.device_id,
            site_id: target.site_id,
            sha256: target.sha256.clone(),
            starting_version: target.starting_version.clone(),
            target_version: target.version.clone(),
        })
        .collect();
    let id = create(
        db,
        "parallel",
        9_999,
        2,
        &evidence(),
        &HashSet::new(),
        targets,
    )
    .await
    .unwrap();
    assert_eq!(claim_wave(db, id, 3, &candidates).await.unwrap().len(), 3);
    id
}

#[tokio::test]
async fn a_dispatch_error_keeps_the_linked_attempt_and_its_last_phase() {
    let db = pool().await;
    let id = started_rollout(&db).await;
    let attempt_id = attempt(&db, 4, "eligible").await;
    link(&db, id, 4, attempt_id).await;
    let mut held = Attempt::load(&db, attempt_id).await.unwrap();
    held.transition(&db, AttemptState::Staging, Some("stage_intent"))
        .await
        .unwrap();
    held.transition(&db, AttemptState::Held, Some("stage_reply_lost"))
        .await
        .unwrap();

    // The error handler has no attempt ID.
    record_result(&db, id, 4, None, false, Some("dispatch_failed"))
        .await
        .unwrap();

    let first = rows(&db, id).await;
    assert_eq!(
        summary(&first),
        [
            ("member_in_flight", Some(1), Some(4), None),
            ("member_failed", Some(1), Some(4), Some("dispatch_failed")),
            ("rollout_held", Some(1), Some(4), Some("dispatch_failed")),
        ]
    );
    for row in &first[1..] {
        assert_eq!(row.attempt_id, Some(attempt_id));
        assert_eq!(row.attempt_outcome.as_deref(), Some("stage_reply_lost"));
        assert_eq!(row.last_phase.as_deref(), Some("staging"));
    }
    let audits: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM audit_events WHERE action='firmware.rollout.held' AND target=?",
    )
    .bind(id.to_string())
    .fetch_one(&db)
    .await
    .unwrap();
    assert_eq!(audits, 1);

    // Recovery moves held to failed. It keeps the original phase.
    sqlx::query("UPDATE firmware_attempts SET state='failed', outcome='recovery_verified'")
        .execute(&db)
        .await
        .unwrap();
    assert_eq!(
        last_phase(&db, attempt_id).await.as_deref(),
        Some("staging")
    );

    // A retry starts a new wave with no stale link. The first rows stay.
    resume(&db, id, "retry").await.unwrap();
    assert_eq!(
        next_dispatch(&db, id, 100, false, true).await.unwrap(),
        Decision::Dispatch { device_id: 4 }
    );
    assert_eq!(member(&db, id, 4).await, ("in_flight".into(), None, None));
    let later = rows(&db, id).await;
    assert_eq!(summary(&later)[..3], summary(&first)[..]);
    assert_eq!(
        summary(&later)[3..],
        [
            ("member_pending", Some(1), Some(4), None),
            ("member_in_flight", Some(2), Some(4), None),
        ]
    );
    assert_eq!(
        later[1].attempt_outcome.as_deref(),
        Some("stage_reply_lost")
    );
}

#[tokio::test]
async fn every_wave_member_keeps_its_own_reason_after_the_first_hold() {
    let db = pool().await;
    let id = claimed_wave(&db).await;
    record_wave_result(&db, id, 2, None, false, Some("snapshot_failed"))
        .await
        .unwrap();
    record_wave_result(&db, id, 1, None, false, Some("site_busy"))
        .await
        .unwrap();
    let unrelated = attempt(&db, 99, "succeeded").await;
    let held = record_wave_result(&db, id, 3, Some(unrelated), true, None)
        .await
        .unwrap();
    assert_eq!(held.held_device_id, Some(2));
    assert_eq!(held.held_reason.as_deref(), Some("snapshot_failed"));
    assert_eq!(
        summary(&rows(&db, id).await),
        [
            ("member_in_flight", Some(1), Some(1), None),
            ("member_in_flight", Some(1), Some(2), None),
            ("member_in_flight", Some(1), Some(3), None),
            ("member_failed", Some(1), Some(2), Some("snapshot_failed")),
            ("rollout_held", Some(1), Some(2), Some("snapshot_failed")),
            ("member_failed", Some(1), Some(1), Some("site_busy")),
            (
                "member_unverified",
                Some(1),
                Some(3),
                Some("unverified_attempt")
            ),
        ]
    );
    // Never link the unrelated attempt.
    assert_eq!(
        member(&db, id, 3).await,
        ("in_flight".into(), None, Some("unverified_attempt".into()))
    );
    // Resume retries the failed members only. The unverified one stays blocked.
    resume(&db, id, "retry").await.unwrap();
    assert_eq!(member(&db, id, 1).await.0, "pending");
    assert_eq!(member(&db, id, 3).await.0, "in_flight");
}

#[tokio::test]
async fn late_results_after_cancellation_are_recorded_and_stay_cancelled() {
    let db = pool().await;
    let id = started_rollout(&db).await;
    cancel(&db, id).await.unwrap();
    let late = record_result(&db, id, 4, None, false, Some("reconnect_failed"))
        .await
        .unwrap();
    assert_eq!(late.status, Status::Cancelled);
    assert_eq!(late.held_reason, None);
    assert_eq!(member(&db, id, 4).await.0, "failed");
    // Only an in-flight member can report after cancellation.
    assert!(matches!(
        record_result(&db, id, 4, None, false, Some("again")).await,
        Err(RolloutError::Transition)
    ));
    assert_eq!(
        next_dispatch(&db, id, 100, false, true).await.unwrap(),
        Decision::Cancelled
    );

    let wave = claimed_wave(&db).await;
    cancel(&db, wave).await.unwrap();
    for device_id in [1, 2] {
        let attempt_id = attempt(&db, device_id, "succeeded").await;
        record_wave_result(&db, wave, device_id, Some(attempt_id), true, None)
            .await
            .unwrap();
    }
    let last = record_wave_result(&db, wave, 3, None, true, None)
        .await
        .unwrap();
    assert_eq!(last.status, Status::Cancelled);
    assert_eq!(
        summary(&rows(&db, wave).await)[3..],
        [
            ("member_succeeded", Some(1), Some(1), None),
            ("member_succeeded", Some(1), Some(2), None),
            (
                "member_unverified",
                Some(1),
                Some(3),
                Some("unverified_attempt")
            ),
        ]
    );
}

#[tokio::test]
async fn cancellation_keeps_the_first_attempt_outcome() {
    let db = pool().await;
    let id = started_rollout(&db).await;
    let attempt_id = attempt(&db, 4, "reconnecting").await;
    link(&db, id, 4, attempt_id).await;
    Attempt::load(&db, attempt_id)
        .await
        .unwrap()
        .transition(&db, AttemptState::Held, Some("reconnect_failed"))
        .await
        .unwrap();
    // Cancellation clears the held attempt before its result commits.
    cancel(&db, id).await.unwrap();
    assert_eq!(
        Attempt::load(&db, attempt_id).await.unwrap().outcome,
        Some("held_cancelled".into())
    );
    record_result(&db, id, 4, None, false, Some("dispatch_failed"))
        .await
        .unwrap();
    let failed = rows(&db, id).await.pop().unwrap();
    assert_eq!(failed.event, "member_failed");
    assert_eq!(failed.attempt_outcome.as_deref(), Some("reconnect_failed"));
    assert_eq!(failed.last_phase.as_deref(), Some("reconnecting"));
}

#[tokio::test]
async fn an_ineligible_hold_carries_the_preflight_rejection() {
    let root = tempfile::tempdir().unwrap();
    let path = root.path().join("data/manager.db");
    let database = crate::bootstrap::storage::Database::open(&path)
        .await
        .unwrap();
    let secrets = crate::recovery::SecretStore::open(
        database.pool().clone(),
        root.path().join("keys"),
        root.path().join("backups"),
    )
    .await
    .unwrap();
    let store = crate::firmware::Store::open(secrets, &path).await.unwrap();
    let db = store.database.clone();
    sqlx::query(
        "INSERT INTO firmware_artifacts (sha256, filename, size) VALUES (?, 'test.bin', 1)",
    )
    .bind("a".repeat(64))
    .execute(&db)
    .await
    .unwrap();
    let id = started_rollout(&db).await;
    record_result(&db, id, 4, None, false, Some("flash failed"))
        .await
        .unwrap();
    resume(&db, id, "retry").await.unwrap();
    // An unresolved attempt blocks preflight before any device read.
    attempt(&db, 4, "held").await;
    let rejection = crate::firmware::dispatch::check_head(&store, id, 4, "", "", "")
        .await
        .unwrap_err();
    // Stop and cutoff take precedence over a rejection.
    for (now, stopped, reason) in [(100, true, "stop"), (9_999, false, "cutoff")] {
        sqlx::query("UPDATE firmware_rollouts SET status='running' WHERE id=?")
            .bind(id)
            .execute(&db)
            .await
            .unwrap();
        decide(&db, id, now, stopped, Some(&rejection))
            .await
            .unwrap();
        let held = rows(&db, id).await.pop().unwrap();
        assert_eq!(held.reason.as_deref(), Some(reason));
        assert_eq!(held.detail, None);
    }
    sqlx::query("UPDATE firmware_rollouts SET status='running' WHERE id=?")
        .bind(id)
        .execute(&db)
        .await
        .unwrap();
    decide(&db, id, 100, false, Some(&rejection)).await.unwrap();
    let held = rows(&db, id).await.pop().unwrap();
    assert_eq!(held.event, "rollout_held");
    assert_eq!(held.reason.as_deref(), Some("ineligible"));
    assert_eq!(
        held.detail.as_deref(),
        Some("Firmware work or recovery blocks this device.")
    );
    // The member has no current claim or attempt.
    assert_eq!((held.claim_id, held.attempt_id), (None, None));

    // A claim orphaned by a restart is still in flight. Its hold has the detail.
    let orphan = claimed_wave(&db).await;
    decide(&db, orphan, 100, false, Some("Device is offline."))
        .await
        .unwrap();
    let held = rows(&db, orphan).await.pop().unwrap();
    assert_eq!(held.detail.as_deref(), Some("Device is offline."));
    assert_eq!(held.claim_id, Some(1));
}

#[tokio::test]
async fn evidence_is_append_only_and_commits_with_the_hold() {
    let db = pool().await;
    let id = started_rollout(&db).await;
    hold(&db, id, Some(4), "stop").await.unwrap();
    hold(&db, id, Some(4), "cutoff").await.unwrap();
    assert_eq!(
        summary(&rows(&db, id).await),
        [
            ("member_in_flight", Some(1), Some(4), None),
            ("rollout_held", Some(1), Some(4), Some("stop")),
        ]
    );
    for statement in [
        "UPDATE firmware_rollout_halt_evidence SET reason='changed'",
        "DELETE FROM firmware_rollout_halt_evidence",
    ] {
        assert!(sqlx::query(statement).execute(&db).await.is_err());
    }

    // A hold that cannot record its evidence does not commit.
    resume(&db, id, "retry").await.unwrap();
    sqlx::raw_sql(
        "CREATE TRIGGER reject_evidence BEFORE INSERT ON firmware_rollout_halt_evidence
         BEGIN SELECT RAISE(ABORT, 'reject'); END;",
    )
    .execute(&db)
    .await
    .unwrap();
    assert!(hold(&db, id, Some(4), "stop").await.is_err());
    assert_eq!(load(&db, id).await.unwrap().status, Status::Running);
}

#[tokio::test]
async fn restart_records_the_interrupted_phase() {
    let db = pool().await;
    let id = started_rollout(&db).await;
    let active = attempt(&db, 4, "activating").await;
    link(&db, id, 4, active).await;
    crate::firmware::leases::reconcile(&db).await.unwrap();
    let evidence = rows(&db, id).await;
    assert_eq!(
        summary(&evidence)[1..],
        [
            (
                "member_held",
                Some(1),
                Some(4),
                Some("interrupted_by_restart")
            ),
            (
                "rollout_held",
                Some(1),
                Some(4),
                Some("interrupted_by_restart")
            ),
        ]
    );
    assert_eq!(evidence[1].last_phase.as_deref(), Some("activating"));
}

#[tokio::test]
async fn only_the_evidence_view_returns_halt_evidence() {
    let db = pool().await;
    let id = started_rollout(&db).await;
    let rollout = record_result(&db, id, 4, None, false, Some("flash failed"))
        .await
        .unwrap();
    let full = view_with_evidence(&db, &rollout, true).await.unwrap();
    assert_eq!(full["halt_evidence"][1]["event"], "member_failed");
    assert_eq!(full["halt_evidence"][1]["reason"], "flash failed");
    assert!(view(&db, &rollout).await.unwrap()["halt_evidence"].is_null());
    let mut conn = db.acquire().await.unwrap();
    let failures = halt_evidence(&mut conn, id, true).await.unwrap();
    assert_eq!(failures.len(), 2);
}
