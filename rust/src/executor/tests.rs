use super::*;

use std::convert::Infallible;

use axum::{ServiceExt, body::Body, extract::Request};

async fn send(
    mut app: impl ServiceExt<Request, Response = Response, Error = Infallible>,
    request: Request,
) -> StatusCode {
    app.call(request).await.unwrap().status()
}

async fn cancel(service: &Service, lease: &Lease) -> StatusCode {
    let request = Request::post(format!("/api/config-jobs/{}/cancel", lease.job_id()))
        .extension(InventoryActor::for_test())
        .body(Body::empty())
        .unwrap();
    send(crate::executor::router(service.pool().clone()), request).await
}

#[tokio::test]
async fn cancel_before_permit_retires_claim_without_starting_an_attempt() {
    let (_directory, service) = setup().await;
    let lease = admitted_claim(&service, "[1]").await;
    assert_eq!(cancel(&service, &lease).await, StatusCode::NO_CONTENT);

    assert!(matches!(
        service.queue.grant_permit(&lease, 1, &FENCE, clock).await,
        Err(QueueError::TransitionRejected)
    ));
    let next = insert_job(&service, "next", "[1]").await;
    assert_eq!(claim(&service).await.job_id(), next);
    let status = crate::executor::status(service.pool(), lease.job_id())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        status.0,
        json!({"job_id": lease.job_id(), "state": "cancelled"})
    );
}

#[tokio::test]
async fn permit_before_cancel_preserves_recovery_and_stops_remaining_targets() {
    let (_directory, service) = setup().await;
    let lease = admitted_claim(&service, "[1,2]").await;
    let permit = service
        .queue
        .grant_permit(&lease, 1, &FENCE, clock)
        .await
        .unwrap();
    assert_eq!(cancel(&service, &lease).await, StatusCode::NO_CONTENT);

    let status = crate::executor::status(service.pool(), lease.job_id())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        status.0,
        json!({"job_id": lease.job_id(), "state": "dispatching", "cancel_requested": true,
               "attempt": {"id": permit.attempt_id(), "state": "recovery_pending"}})
    );
    let ordered: bool = sqlx::query_scalar(
        "SELECT EXISTS (SELECT 1 FROM audit_events WHERE action = 'config_job.cancel' AND id > ?)",
    )
    .bind(permit.attempt_id())
    .fetch_one(service.pool())
    .await
    .unwrap();
    assert!(ordered);
    service
        .queue
        .record_outcome(&lease, AttemptOutcome::Succeeded, clock)
        .await
        .unwrap();
    let status = crate::executor::status(service.pool(), lease.job_id())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        status.0,
        json!({"job_id": lease.job_id(), "state": "cancelled",
               "attempt": {"id": permit.attempt_id(), "state": "succeeded"}})
    );
}

#[tokio::test]
async fn rejects_stale_lease_ap_approval_epoch_and_window() {
    let (_directory, service) = setup().await;
    let stale = admitted_claim(&service, "[2]").await;
    let now = ClockReading {
        monotonic: clock().monotonic + Duration::from_secs(61),
        ..clock()
    };
    let lease = overnight_claim(&service, stale.job_id(), now).await;
    assert!(lease.generation() > stale.generation());
    assert!(matches!(
        service.queue.grant_permit(&stale, 2, &FENCE, || now).await,
        Err(QueueError::TransitionRejected)
    ));
    let disabled = WindowSettings {
        enabled: false,
        ..WINDOW
    };
    for fence in [
        DispatchFence { ap_id: 2, ..FENCE },
        DispatchFence {
            intent_digest: &[2],
            ..FENCE
        },
        DispatchFence {
            restore_epoch: 1,
            ..FENCE
        },
        DispatchFence {
            window: &disabled,
            ..FENCE
        },
    ] {
        assert!(matches!(
            service.queue.grant_permit(&lease, 2, &fence, || now).await,
            Err(QueueError::TransitionRejected)
        ));
    }
    let permit = service
        .queue
        .grant_permit(&lease, 2, &FENCE, || now)
        .await
        .unwrap();
    assert_eq!(permit.target_id(), 2);
}

#[tokio::test]
async fn migration_preserves_a_legacy_dispatch_marker() -> Result<(), Box<dyn std::error::Error>> {
    use crate::bootstrap::storage::MIGRATIONS;
    use sqlx::{Connection, migrate::Migrator};

    let mut conn = SqliteConnection::connect("sqlite::memory:").await?;
    let prior = Migrator::with_migrations(
        MIGRATIONS
            .iter()
            .take_while(|migration| migration.version < 20)
            .cloned()
            .collect(),
    );
    prior.run(&mut conn).await?;
    sqlx::raw_sql(
        "INSERT INTO audit_events (id, actor, request_id, action) VALUES (1, 'operator', 'a', 'write');
         INSERT INTO queue_jobs VALUES (1, 'config:a', '1', 'dispatching', 0, 0);
         INSERT INTO config_job_admission
             (job_id, actor_id, actor, request_id, intent_digest, intent_json, target_ids,
              dispatch_target_id, dispatch_audit_id, dispatch_window_start_date,
              dispatch_window_cutoff_at)
         VALUES (1, 1, 'operator', 'a', X'01', '{}', '[1]', 1, 1, '2020-12-09', 1);",
    )
    .execute(&mut conn)
    .await?;
    MIGRATIONS.run(&mut conn).await?;
    assert!(!crate::executor::prepare_restore(&mut conn).await?);
    Ok(())
}
