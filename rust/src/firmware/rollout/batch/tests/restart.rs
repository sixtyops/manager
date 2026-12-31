use super::*;
use crate::firmware::{
    leases,
    rollout::{Decision, next_dispatch},
};

type TestResult = Result<(), Box<dyn std::error::Error>>;

async fn claim(parallel: bool) -> Result<(SqlitePool, i64), Box<dyn std::error::Error>> {
    let db = test_db().await?;
    let mut targets = vec![target(1, 10, Kind::Ap, "10.0.1.1")];
    seed_device(&db, 1, "10.0.1.1", 10, "ap", None).await?;
    if parallel {
        seed_device(&db, 2, "10.0.2.1", 20, "ap", None).await?;
        targets.push(target(2, 20, Kind::Ap, "10.0.2.1"));
    }
    let id = create(
        &db,
        "restart",
        9_999_999_999_999,
        if parallel { 2 } else { 1 },
        &roam_evidence(),
        &HashSet::new(),
        targets,
    )
    .await?;
    if parallel {
        let wave = select_wave_candidates(&db, id, 2).await?;
        assert_eq!(claim_wave(&db, id, 2, &wave).await?.len(), 2);
    } else {
        assert_eq!(
            next_dispatch(&db, id, 100, false, true).await?,
            Decision::Dispatch { device_id: 1 }
        );
    }
    Ok((db, id))
}

async fn restart(parallel: bool, state: &str, outcome: &str, reason: Option<&str>) -> TestResult {
    let (db, id) = claim(parallel).await?;
    sqlx::query("INSERT INTO firmware_artifacts (sha256,filename,size) VALUES (?, 'test.bin',1)")
        .bind("a".repeat(64))
        .execute(&db)
        .await?;
    sqlx::query(
        "INSERT INTO firmware_attempts
        (device_id,artifact_sha256,model,starting_version,target_version,state,outcome)
        SELECT device_id,artifact_sha256,model,starting_version,target_version,
            CASE WHEN device_id=1 THEN ? ELSE 'succeeded' END,
            CASE WHEN device_id=1 THEN ? ELSE 'verified' END
        FROM firmware_rollout_devices WHERE device_id!=1 OR ?!='missing'",
    )
    .bind(state)
    .bind(outcome)
    .bind(state)
    .execute(&db)
    .await?;
    sqlx::raw_sql(
        "UPDATE firmware_rollout_devices AS d SET attempt_id=(
        SELECT id FROM firmware_attempts WHERE device_id=d.device_id);
        CREATE TRIGGER no_new_attempt BEFORE INSERT ON firmware_attempts
        BEGIN SELECT RAISE(ABORT,'second attempt'); END;
        CREATE TRIGGER no_redispatch BEFORE UPDATE ON firmware_attempts
        BEGIN SELECT RAISE(ABORT,'terminal attempt changed'); END;
        CREATE TRIGGER no_write_job BEFORE INSERT ON queue_jobs
        BEGIN SELECT RAISE(ABORT,'new write job'); END;",
    )
    .execute(&db)
    .await?;
    leases::reconcile(&db).await?;
    let rollout = load(&db, id).await?;
    assert_eq!(
        rollout.status,
        if reason.is_some() {
            Status::Held
        } else {
            Status::Complete
        }
    );
    assert_eq!(rollout.held_reason.as_deref(), reason);
    assert_eq!(rollout.held_device_id, reason.map(|_| 1));
    let members: Vec<String> =
        sqlx::query_scalar("SELECT status FROM firmware_rollout_devices ORDER BY device_id")
            .fetch_all(&db)
            .await?;
    assert_eq!(
        members[0],
        if reason.is_some() {
            "failed"
        } else {
            "succeeded"
        }
    );
    if parallel {
        assert_eq!(members[1], "succeeded");
    }
    let changes = sqlx::query_scalar::<_, i64>("SELECT total_changes()")
        .fetch_one(&db)
        .await?;
    leases::reconcile(&db).await?;
    assert_eq!(
        sqlx::query_scalar::<_, i64>("SELECT total_changes()")
            .fetch_one(&db)
            .await?,
        changes
    );
    let audited: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM audit_events e JOIN firmware_rollout_devices d
         ON e.target=CAST(d.rollout_id AS TEXT)
         AND json_extract(e.detail_json,'$.device_id')=d.device_id
         AND json_extract(e.detail_json,'$.status')=d.status
         WHERE e.action='firmware.rollout.step' AND e.actor='system'",
    )
    .fetch_one(&db)
    .await?;
    assert_eq!(audited, if parallel { 2 } else { 1 });
    if parallel {
        assert!(matches!(
            select_wave_candidates(&db, id, 2).await,
            Err(RolloutError::Transition)
        ));
    } else {
        assert!(matches!(
            next_dispatch(&db, id, 100, false, true).await?,
            Decision::Complete | Decision::Held { .. }
        ));
    }
    Ok(())
}

#[tokio::test]
async fn restart_serial_failed() -> TestResult {
    restart(false, "failed", "verify_failed", Some("verify_failed")).await
}

#[tokio::test]
async fn restart_serial_succeeded() -> TestResult {
    restart(false, "succeeded", "verified", None).await
}

#[tokio::test]
async fn restart_serial_missing() -> TestResult {
    restart(false, "missing", "", Some("missing_attempt")).await
}

#[tokio::test]
async fn restart_serial_unverified() -> TestResult {
    restart(false, "succeeded", "", Some("unverified_attempt")).await
}

#[tokio::test]
async fn restart_parallel_failed() -> TestResult {
    restart(true, "failed", "verify_failed", Some("verify_failed")).await
}

#[tokio::test]
async fn restart_parallel_succeeded() -> TestResult {
    restart(true, "succeeded", "verified", None).await
}

#[tokio::test]
async fn restart_parallel_missing() -> TestResult {
    restart(true, "missing", "", Some("missing_attempt")).await
}

#[tokio::test]
async fn restart_parallel_unverified() -> TestResult {
    restart(true, "succeeded", "", Some("unverified_attempt")).await
}
