#![allow(clippy::unwrap_used)]

use super::*;
use crate::{
    auth::Admin,
    bootstrap::storage::Database,
    queue::{Claim, Lease, LeaseRequest, Transition},
};

async fn setup() -> (tempfile::TempDir, Service) {
    let directory = tempfile::tempdir().unwrap();
    let database = Database::open(&directory.path().join("data/manager.db"))
        .await
        .unwrap();
    let service = Service::open(database.pool()).await.unwrap();
    sqlx::raw_sql(
        "INSERT INTO sites (id, name) VALUES (1, 'lab');
         INSERT INTO secret_versions VALUES ('fixture', 1, 'verified', 1, 'fixture');
         INSERT INTO devices (id, ip, site_id, vendor, model, role, secret_id, secret_version)
         VALUES (1, '192.0.2.1', 1, 'tachyon', 'fixture', 'ap', 'fixture', 1);",
    )
    .execute(service.pool())
    .await
    .unwrap();
    (directory, service)
}

async fn claim(service: &Service, targets: &str) -> Option<Lease> {
    let now = clock();
    let id = service
        .queue
        .enqueue("fixture", "1", now.utc_ms)
        .await
        .unwrap();
    sqlx::query(
        "INSERT INTO config_job_admission (job_id, actor_id, actor, request_id, intent_digest, target_ids)
         VALUES (?, 1, 'operator', 'request', X'01', ?)",
    ).bind(id).bind(targets).execute(service.pool()).await.unwrap();
    let request = LeaseRequest::new("worker", now, now.utc_ms + 60_000).unwrap();
    match service.queue.claim("1", &request, clock).await.unwrap() {
        Some(Claim::Ready(lease)) => Some(lease),
        _ => None,
    }
}

#[tokio::test]
async fn stop_racing_permit_serializes_dispatch_and_blocks_all_later_grants() {
    let (_directory, service) = setup().await;
    let lease = claim(&service, "[1]").await.unwrap();
    let admin = Admin::for_test();
    let (stopped, permit) = tokio::join!(
        stop::update(service.pool(), &admin, true, Some("maintenance")),
        service.queue.grant_permit(&lease, 1, clock),
    );
    stopped.unwrap();
    assert!(permit.is_ok() || matches!(permit, Err(QueueError::TransitionRejected)));
    assert!(matches!(
        service.queue.grant_permit(&lease, 1, clock).await,
        Err(QueueError::TransitionRejected)
    ));
    let (before, after): (i64, i64) = sqlx::query_as(
        "SELECT count(*) FILTER (WHERE a.id < stop.id), count(*) FILTER (WHERE a.id > stop.id)
         FROM audit_events a CROSS JOIN (SELECT id FROM audit_events WHERE action = 'stop') stop
         WHERE a.action = 'write' AND json_extract(a.detail_json, '$.result') = 'started'",
    )
    .fetch_one(service.pool())
    .await
    .unwrap();
    assert_eq!(before, i64::from(permit.is_ok()));
    assert_eq!(after, 0);
}

#[tokio::test]
async fn empty_target_set_and_unfenced_dispatch_cannot_grant_permits() {
    let (_directory, service) = setup().await;
    let lease = claim(&service, "[]").await.unwrap();
    assert!(matches!(
        service.queue.grant_permit(&lease, 1, clock).await,
        Err(QueueError::TransitionRejected)
    ));
    assert!(matches!(
        service
            .queue
            .transition(&lease, clock, Transition::RecordDispatch)
            .await,
        Err(QueueError::TransitionRejected)
    ));
}

#[tokio::test]
async fn permit_audit_failure_rolls_back_dispatch_intent() {
    let (_directory, service) = setup().await;
    let lease = claim(&service, "[1]").await.unwrap();
    sqlx::query(
        "CREATE TRIGGER reject_start BEFORE INSERT ON audit_events WHEN NEW.action = 'write'
         BEGIN SELECT RAISE(ABORT, 'audit unavailable'); END",
    )
    .execute(service.pool())
    .await
    .unwrap();
    assert!(matches!(
        service.queue.grant_permit(&lease, 1, clock).await,
        Err(QueueError::Storage(_))
    ));
    let state: String = sqlx::query_scalar("SELECT state FROM queue_jobs WHERE id = ?")
        .bind(lease.job_id())
        .fetch_one(service.pool())
        .await
        .unwrap();
    assert_eq!(state, "claimed");
    sqlx::query("DROP TRIGGER reject_start")
        .execute(service.pool())
        .await
        .unwrap();
    let permit = service.queue.grant_permit(&lease, 1, clock).await.unwrap();
    assert_eq!((permit.job_id, permit.target_id), (lease.job_id(), 1));
    assert!(matches!(
        service.queue.grant_permit(&lease, 1, clock).await,
        Err(QueueError::TransitionRejected)
    ));
}
