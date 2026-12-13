use super::*;

use std::convert::Infallible;

use axum::{ServiceExt, body::Body, extract::Request};

const NO_ATTEMPTS: [(i64, Option<i64>); 0] = [];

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
async fn permit_refuses_dispatch_without_a_hardware_armed_grant() {
    let (_directory, service, store) = setup().await;
    let lease = admitted_claim(&service, &store, "[1]").await;
    sqlx::query("DELETE FROM armed_grants WHERE plan_digest='01'")
        .execute(service.pool())
        .await
        .unwrap();

    assert!(matches!(
        service
            .queue
            .grant_permit(&store, &lease, 1, &FENCE, clock)
            .await,
        Err(QueueError::HardwareArmingRequired)
    ));
    assert_eq!(attempt_reservations(service.pool()).await, NO_ATTEMPTS);
}

#[tokio::test]
async fn cancel_before_permit_retires_claim_without_starting_an_attempt() {
    let (_directory, service, store) = setup().await;
    let lease = admitted_claim(&service, &store, "[1]").await;
    assert_eq!(cancel(&service, &lease).await, StatusCode::NO_CONTENT);

    assert!(matches!(
        service
            .queue
            .grant_permit(&store, &lease, 1, &FENCE, clock)
            .await,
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

async fn finish_restore_poll(service: &Service, lease: &Lease, now: ClockReading) -> String {
    let mut tx = service.pool().begin_with("BEGIN IMMEDIATE").await.unwrap();
    let key = service
        .queue
        .finish_poll(&mut tx, lease, 1, true, || now)
        .await
        .unwrap()
        .unwrap();
    sqlx::query(
        "UPDATE devices SET last_seen_at = ?1, observed_at = ?1, next_poll_at = ?1 + 90,
                            last_poll_operation_key = ?2 WHERE id = 1",
    )
    .bind(now.utc_ms / 1_000)
    .bind(&key)
    .execute(&mut *tx)
    .await
    .unwrap();
    tx.commit().await.unwrap();
    key
}

#[tokio::test]
async fn expired_restore_claim_requires_cancellation_before_refresh_and_replacement() {
    let (_directory, service, store) = setup().await;
    sqlx::query("UPDATE devices SET model = 'TNA-301' WHERE id = 1")
        .execute(service.pool())
        .await
        .unwrap();
    let observed = clock();
    let original_poll = LeaseRequest::new("poller", observed, observed.utc_ms + 15_000).unwrap();
    let poll = service
        .queue
        .claim_poll(1, 0, "1", &original_poll, || observed)
        .await
        .unwrap()
        .unwrap();
    let original_key = finish_restore_poll(&service, &poll, observed).await;

    let restore = insert_job(&service, "abandoned-restore", "[1]").await;
    let abandoned = overnight_claim(&service, restore, observed).await;
    assert_eq!(state(&service, &abandoned).await, "claimed");
    assert_eq!(attempt_reservations(service.pool()).await, NO_ATTEMPTS);

    let resumed = ClockReading {
        utc_ms: observed.utc_ms + 270_000,
        monotonic: observed.monotonic + Duration::from_secs(270),
    };
    let (expires_at, observed_at): (i64, i64) = sqlx::query_as(
        "SELECT expires_at, observed_at FROM queue_site_leases, devices
         WHERE job_id = ? AND devices.id = 1",
    )
    .bind(abandoned.job_id())
    .fetch_one(service.pool())
    .await
    .unwrap();
    assert!(resumed.utc_ms >= expires_at);
    assert_eq!(resumed.utc_ms / 1_000 - observed_at, 270);

    let refresh = LeaseRequest::new("poller", resumed, resumed.utc_ms + 15_000).unwrap();
    assert!(
        service
            .queue
            .claim_poll(1, 0, "1", &refresh, || resumed)
            .await
            .unwrap()
            .is_none()
    );
    assert_eq!(cancel(&service, &abandoned).await, StatusCode::NO_CONTENT);
    let poll = service
        .queue
        .claim_poll(1, 0, "1", &refresh, || resumed)
        .await
        .unwrap()
        .unwrap();
    let refreshed_key = finish_restore_poll(&service, &poll, resumed).await;
    assert_ne!(original_key, refreshed_key);

    let replacement = insert_job(&service, "replacement-restore", "[1]").await;
    assert_ne!(abandoned.job_id(), replacement);
    approve_fixture_job(&store, replacement, resumed.utc_ms).await;
    let lease = overnight_claim(&service, replacement, resumed).await;
    let permit = service
        .queue
        .grant_permit(&store, &lease, 1, &FENCE, || resumed)
        .await
        .unwrap();
    service
        .queue
        .record_outcome(
            &lease,
            (permit.target_id(), permit.attempt_id()),
            AttemptOutcome::Succeeded,
            || resumed,
        )
        .await
        .unwrap();

    let (cancelled, claimed, pending): (bool, i64, i64) = sqlx::query_as(
        "SELECT cancelled_at IS NOT NULL,
                (SELECT count(*) FROM queue_jobs WHERE state = 'claimed'),
                (SELECT count(*) FROM config_write_attempts WHERE outcome IS NULL)
         FROM config_job_admission WHERE job_id = ?",
    )
    .bind(abandoned.job_id())
    .fetch_one(service.pool())
    .await
    .unwrap();
    assert_eq!((cancelled, claimed, pending), (true, 0, 0));
    assert_eq!(state(&service, &lease).await, "done");
}

#[tokio::test]
async fn failed_readback_preserves_the_committed_attempt_for_the_next_worker() {
    let (directory, service, store) = setup().await;
    let lease = admitted_claim(&service, &store, "[1]").await;
    let job = lease.job_id();
    let database = Database::open(&directory.path().join("data/manager.db"))
        .await
        .unwrap();
    let attempt = std::cell::Cell::new(0);
    let lookup = "SELECT id, outcome FROM config_write_attempts WHERE job_id = ?";
    assert!(
        service
            .queue
            .dispatch_config(&store, &lease, 1, &FENCE, clock, async |permit| {
                let row: (i64, Option<String>) = sqlx::query_as(lookup)
                    .bind(job)
                    .fetch_one(database.pool())
                    .await
                    .unwrap();
                assert_eq!(row, (permit.attempt_id(), None));
                attempt.set(permit.attempt_id());
                true
            })
            .await
            .unwrap()
    );
    assert!(
        !service
            .queue
            .reconcile_config(&lease, clock, async |_, _| None)
            .await
            .unwrap()
    );
    drop(service);
    let now = clock();
    let resumed = ClockReading {
        utc_ms: now.utc_ms + 120_000,
        monotonic: now.monotonic + Duration::from_secs(120),
    };
    let queue = Queue::new(database.pool().clone(), ClaimWriter, || resumed)
        .await
        .unwrap();
    let request = LeaseRequest::new("resume", resumed, resumed.utc_ms + 60_000).unwrap();
    let claim = queue
        .claim_scheduled("1", job, &request, || resumed, &WINDOW)
        .await
        .unwrap();
    let ScheduledClaim::Recover(lease) = claim else {
        panic!("Expected recovery of the committed attempt");
    };
    assert!(
        queue
            .reconcile_config(
                &lease,
                || resumed,
                async |target, id| {
                    assert_eq!((target, id), (1, attempt.get()));
                    Some(AttemptOutcome::Succeeded)
                }
            )
            .await
            .unwrap()
    );
    let row: (i64, Option<String>) = sqlx::query_as(lookup)
        .bind(job)
        .fetch_one(database.pool())
        .await
        .unwrap();
    assert_eq!(row, (attempt.get(), Some("succeeded".into())));
}

#[tokio::test]
async fn permit_before_cancel_preserves_recovery_and_stops_remaining_targets() {
    let (_directory, service, store) = setup().await;
    let lease = admitted_claim(&service, &store, "[1,2]").await;
    let permit = service
        .queue
        .grant_permit(&store, &lease, 1, &FENCE, clock)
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
        .record_outcome(
            &lease,
            (permit.target_id(), permit.attempt_id()),
            AttemptOutcome::Succeeded,
            clock,
        )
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
    let (_directory, service, store) = setup().await;
    let stale = admitted_claim(&service, &store, "[2]").await;
    let now = ClockReading {
        monotonic: clock().monotonic + Duration::from_secs(61),
        ..clock()
    };
    let lease = overnight_claim(&service, stale.job_id(), now).await;
    assert!(lease.generation() > stale.generation());
    assert!(matches!(
        service
            .queue
            .grant_permit(&store, &stale, 2, &FENCE, || now)
            .await,
        Err(QueueError::TransitionRejected)
    ));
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
    ] {
        assert!(matches!(
            service
                .queue
                .grant_permit(&store, &lease, 2, &fence, || now)
                .await,
            Err(QueueError::TransitionRejected)
        ));
    }
    let permit = service
        .queue
        .grant_permit(&store, &lease, 2, &FENCE, || now)
        .await
        .unwrap();
    assert_eq!(permit.target_id(), 2);
}

#[tokio::test]
async fn permit_rechecks_schedule_changes_committed_after_claim() {
    let (_directory, service, store) = setup().await;
    let lease = admitted_claim(&service, &store, "[1]").await;

    for (key, value) in [("schedule_end_hour", "23"), ("schedule_enabled", "false")] {
        sqlx::query("UPDATE settings SET value = ? WHERE key = ?")
            .bind(value)
            .bind(key)
            .execute(service.pool())
            .await
            .unwrap();
        assert!(matches!(
            service
                .queue
                .grant_permit(&store, &lease, 1, &FENCE, clock)
                .await,
            Err(QueueError::TransitionRejected)
        ));
        sqlx::query(
            "UPDATE settings SET value = CASE key WHEN 'schedule_end_hour' THEN '4' ELSE 'true' END
             WHERE key = ?",
        )
        .bind(key)
        .execute(service.pool())
        .await
        .unwrap();
    }
    assert!(
        service
            .queue
            .grant_permit(&store, &lease, 1, &FENCE, clock)
            .await
            .is_ok()
    );
}

#[tokio::test]
async fn dispatch_holds_job_when_firmware_expires_between_permit_clock_reads() {
    let (_directory, service, store) = setup().await;
    let lease = admitted_claim(&service, &store, "[1,2]").await;
    sqlx::query("UPDATE devices SET last_seen_at = last_seen_at + 1 WHERE id = 1")
        .execute(service.pool())
        .await
        .unwrap();
    let observed = clock();
    let first = ClockReading {
        utc_ms: observed.utc_ms + 179_999,
        ..observed
    };
    let second = ClockReading {
        utc_ms: observed.utc_ms + 180_001,
        monotonic: observed.monotonic + Duration::from_millis(2),
    };
    let readings = std::cell::Cell::new(0);
    let read_clock = || {
        let index = readings.get();
        readings.set(index + 1);
        [first, second][index]
    };

    let result = service
        .queue
        .dispatch_config(&store, &lease, 1, &FENCE, read_clock, async |_| {
            panic!("Expired firmware must prevent dispatch")
        })
        .await;
    assert!(matches!(result, Err(QueueError::TransitionRejected)));
    assert_eq!(readings.get(), 2);
    assert_eq!(state(&service, &lease).await, "held");
    assert_eq!(attempt_reservations(service.pool()).await, NO_ATTEMPTS);
}

#[tokio::test]
async fn dispatch_rejects_fence_for_another_ap_without_recording_an_attempt() {
    let (_directory, service, store) = setup().await;
    sqlx::raw_sql(
        "INSERT INTO secret_versions VALUES ('fixture-3', 1, 'verified', 1, 'fixture');
         INSERT INTO devices (id, ip, site_id, vendor, model, role, secret_id, secret_version)
         VALUES (3, '192.0.2.3', 1, 'tachyon', 'fixture', 'ap', 'fixture-3', 1);",
    )
    .execute(service.pool())
    .await
    .unwrap();
    let lease = admitted_claim(&service, &store, "[2]").await;
    let wrong_ap = DispatchFence { ap_id: 3, ..FENCE };
    let result = service
        .queue
        .dispatch_config(&store, &lease, 2, &wrong_ap, clock, async |_| {
            panic!("A fence for another AP must prevent dispatch")
        })
        .await;

    assert!(matches!(result, Err(QueueError::TransitionRejected)));
    assert_eq!(attempt_reservations(service.pool()).await, NO_ATTEMPTS);
}

#[tokio::test]
async fn concurrent_dispatches_on_the_same_ap_record_one_attempt() {
    let (_directory, service, store) = setup().await;
    let first_lease = admitted_claim(&service, &store, "[2]").await;
    let second_job = insert_job(&service, "second-dispatch", "[1]").await;
    let (started, wait_for_adapter) = tokio::sync::oneshot::channel();
    let (finish, wait_for_second_dispatch) = tokio::sync::oneshot::channel();

    let first = service.queue.dispatch_config(
        &store,
        &first_lease,
        2,
        &FENCE,
        clock,
        async move |permit| {
            started.send(permit.attempt_id()).unwrap();
            wait_for_second_dispatch.await.unwrap();
            true
        },
    );
    let second = async {
        let first_attempt = wait_for_adapter.await.unwrap();
        // Move the AP so the second job has an independent site lease.
        sqlx::raw_sql(
            "INSERT INTO sites (id, name) VALUES (2, 'second site');
             UPDATE devices SET site_id = 2 WHERE site_id = 1;
             UPDATE queue_jobs SET site_id = '2' WHERE state = 'queued';",
        )
        .execute(service.pool())
        .await
        .unwrap();
        let now = clock();
        approve_fixture_job(&store, second_job, now.utc_ms).await;
        let request = LeaseRequest::new("second-worker", now, now.utc_ms + 60_000).unwrap();
        let ScheduledClaim::Ready { lease, .. } = service
            .queue
            .claim_scheduled("2", second_job, &request, || now, &WINDOW)
            .await
            .unwrap()
        else {
            panic!("Expected a scheduled claim at the new site")
        };
        let result = service
            .queue
            .dispatch_config(&store, &lease, 1, &FENCE, clock, async |_| {
                panic!("An outstanding attempt must reserve the AP")
            })
            .await;
        finish.send(()).unwrap();
        (first_attempt, result)
    };
    let (first, (attempt, second)) = tokio::join!(first, second);

    assert!(first.unwrap());
    assert!(matches!(second, Err(QueueError::TransitionRejected)));
    assert_eq!(
        attempt_reservations(service.pool()).await,
        [(attempt, Some(FENCE.ap_id))]
    );
}

async fn attempt_reservations(pool: &SqlitePool) -> Vec<(i64, Option<i64>)> {
    sqlx::query_as("SELECT id, ap_id FROM config_write_attempts ORDER BY id")
        .fetch_all(pool)
        .await
        .unwrap()
}

#[tokio::test]
async fn pending_attempt_reserves_cpe_after_it_moves_to_another_site() {
    let (_directory, service, store) = setup().await;
    let old = admitted_claim(&service, &store, "[2]").await;
    let permit = service
        .queue
        .grant_permit(&store, &old, 2, &FENCE, clock)
        .await
        .unwrap();
    let job = insert_job(&service, "moved", "[2]").await;
    sqlx::raw_sql(
        "INSERT INTO sites (id, name) VALUES (2, 'second site');
         INSERT INTO secret_versions VALUES ('fixture-3', 1, 'verified', 1, 'fixture');
         INSERT INTO devices (id, ip, site_id, vendor, model, role, secret_id, secret_version)
         VALUES (3, '192.0.2.3', 2, 'tachyon', 'fixture', 'ap', 'fixture-3', 1);
         UPDATE devices SET site_id = 2, parent_device_id = 3 WHERE id = 2;
         UPDATE queue_jobs SET site_id = '2' WHERE state = 'queued';",
    )
    .execute(service.pool())
    .await
    .unwrap();
    let now = clock();
    approve_fixture_job(&store, job, now.utc_ms).await;
    let request = LeaseRequest::new("worker", now, now.utc_ms + 60_000).unwrap();
    let ScheduledClaim::Ready { lease, .. } = service
        .queue
        .claim_scheduled("2", job, &request, || now, &WINDOW)
        .await
        .unwrap()
    else {
        panic!("Expected a scheduled claim at the new site")
    };
    let fence = DispatchFence { ap_id: 3, ..FENCE };
    assert!(matches!(
        service
            .queue
            .grant_permit(&store, &lease, 2, &fence, clock)
            .await,
        Err(QueueError::TransitionRejected)
    ));
    let error = sqlx::query(
        "INSERT INTO config_write_attempts
             (id, job_id, target_id, ap_id, lease_generation, intent_digest, started_at)
         SELECT (SELECT max(id) FROM audit_events), ?, target_id, 3, ?, intent_digest, started_at
         FROM config_write_attempts WHERE id = ?",
    )
    .bind(job)
    .bind(lease.generation())
    .bind(permit.attempt_id())
    .execute(service.pool())
    .await
    .unwrap_err();
    assert!(error.as_database_error().is_some_and(|error| {
        error.message() == "Target already has an unresolved write attempt"
    }));
    service
        .queue
        .record_outcome(
            &old,
            (permit.target_id(), permit.attempt_id()),
            AttemptOutcome::Succeeded,
            clock,
        )
        .await
        .unwrap();
    assert!(
        service
            .queue
            .grant_permit(&store, &lease, 2, &fence, clock)
            .await
            .is_ok()
    );
}

#[tokio::test]
async fn outcome_requires_an_unresolved_attempt_before_clearing_the_marker() {
    let (_directory, service, store) = setup().await;
    let lease = admitted_claim(&service, &store, "[1]").await;
    let permit = service
        .queue
        .grant_permit(&store, &lease, 1, &FENCE, clock)
        .await
        .unwrap();
    assert!(matches!(
        service
            .queue
            .record_outcome(
                &lease,
                (2, permit.attempt_id()),
                AttemptOutcome::Failed,
                clock
            )
            .await,
        Err(QueueError::TransitionRejected)
    ));
    sqlx::query("DELETE FROM config_write_attempts WHERE id = ?")
        .bind(permit.attempt_id())
        .execute(service.pool())
        .await
        .unwrap();

    assert!(matches!(
        service
            .queue
            .record_outcome(
                &lease,
                (permit.target_id(), permit.attempt_id()),
                AttemptOutcome::Failed,
                clock
            )
            .await,
        Err(QueueError::TransitionRejected)
    ));
    let status = crate::executor::status(service.pool(), lease.job_id())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        status.0,
        json!({"job_id": lease.job_id(), "state": "dispatching",
               "attempt": {"id": permit.attempt_id(), "state": "recovery_pending"}})
    );
}

#[tokio::test]
#[expect(
    clippy::too_many_lines,
    reason = "Keep the migration and recovery fixture with its assertions"
)]
async fn migrated_attempts_block_permits_until_recovery_finishes()
-> Result<(), Box<dyn std::error::Error>> {
    use crate::bootstrap::storage::MIGRATIONS;
    use sqlx::{migrate::Migrator, sqlite::SqliteConnectOptions};

    let directory = tempfile::tempdir()?;
    let pool = SqlitePool::connect_with(
        SqliteConnectOptions::new()
            .filename(directory.path().join("manager.db"))
            .create_if_missing(true),
    )
    .await?;
    let prior = Migrator::with_migrations(
        MIGRATIONS
            .iter()
            .take_while(|migration| migration.version < 20)
            .cloned()
            .collect(),
    );
    prior.run(&pool).await?;
    sqlx::raw_sql(
        "INSERT INTO settings VALUES ('schedule_enabled', 'true'), ('schedule_days', 'wed,thu'),
             ('schedule_start_hour', '22'), ('schedule_end_hour', '4'), ('timezone', 'UTC'),
             ('firmware_window_ramp_minutes', '[120]');
         INSERT INTO users (id, username, password_hash, role) VALUES (1, 'test-admin', 'fixture', 'admin');
         INSERT INTO sites (id, name) VALUES (2, 'current site');
         INSERT INTO secret_versions VALUES ('fixture', 1, 'verified', 1, 'fixture'),
             ('fixture-2', 1, 'verified', 1, 'fixture'), ('fixture-4', 1, 'verified', 1, 'fixture');
         INSERT INTO devices (id, ip, site_id, vendor, model, role, parent_device_id,
                              secret_id, secret_version)
         VALUES (1, '192.0.2.1', 2, 'tachyon', 'fixture', 'ap', NULL, 'fixture', 1),
                (2, '192.0.2.2', 2, 'tachyon', 'fixture', 'cpe', 1, 'fixture-2', 1),
                (4, '192.0.2.4', 2, 'tachyon', 'fixture', 'ap', NULL, 'fixture-4', 1);
         INSERT INTO audit_events (id, actor, request_id, action)
         VALUES (1, 'operator', 'a', 'write'), (2, 'operator', 'b', 'write'),
                (3, 'operator', 'c', 'write');
         INSERT INTO queue_jobs VALUES (1, 'config:a', '1', 'dispatching', 0, 0),
             (2, 'config:b', '3', 'dispatching', 0, 0),
             (3, 'config:c', '4', 'dispatching', 0, 0), (4, 'config:d', '2', 'queued', 0, 0);
         INSERT INTO config_job_admission
             (job_id, actor_id, actor, request_id, intent_digest, intent_json, target_ids,
              dispatch_target_id, dispatch_audit_id, dispatch_window_start_date,
              dispatch_window_cutoff_at)
         VALUES (1, 1, 'operator', 'a', X'01', '{}', '[2]', 2, 1, '2020-12-09', 1),
                (2, 1, 'operator', 'b', X'01', '{}', '[99]', 99, 2, '2020-12-09', 1),
                (3, 1, 'operator', 'c', X'01', '{}', '[1]', 1, 3, '2020-12-09', 1),
                (4, 1, 'operator', 'd', X'01', '{}', '[1,4]', NULL, NULL, NULL, NULL);",
    )
    .execute(&pool)
    .await?;
    crate::bootstrap::storage::migrate(&pool).await?;
    let key_id: i64 = sqlx::query_scalar("INSERT INTO hardware_keys (user_id,credential_id,public_key_sec1,label) VALUES (1,X'01',X'04','executor fixture') RETURNING id")
        .fetch_one(&pool)
        .await?;
    for window in ["2020-12-09", "2020-12-10", "2020-12-11"] {
        sqlx::query("INSERT INTO armed_grants (plan_digest,window_key,key_id,user_id,sign_count,armed_at,expires_at) VALUES ('01',?,?,1,1,unixepoch(),unixepoch()+86400)")
            .bind(window)
            .bind(key_id)
            .execute(&pool)
            .await?;
    }
    let reservations: Vec<Option<i64>> =
        sqlx::query_scalar("SELECT ap_id FROM config_write_attempts ORDER BY id")
            .fetch_all(&pool)
            .await?;
    assert_eq!(reservations, [Some(1), None, Some(1)]);
    assert!(!crate::executor::prepare_restore(&mut *pool.acquire().await?).await?);

    let store = SecretStore::open(
        pool.clone(),
        directory.path().join("keys"),
        directory.path().join("backups"),
    )
    .await?;
    let queue = Queue::new(pool.clone(), ClaimWriter, clock).await?;
    let now = clock();
    approve_fixture_job(&store, 4, now.utc_ms).await;
    let request = LeaseRequest::new("worker", now, now.utc_ms + 60_000)?;
    let ScheduledClaim::Ready { lease, .. } = queue
        .claim_scheduled("2", 4, &request, || now, &WINDOW)
        .await?
    else {
        panic!("Expected a claim at the current site")
    };
    let other_ap = DispatchFence { ap_id: 4, ..FENCE };
    assert!(matches!(
        queue
            .grant_permit(&store, &lease, 4, &other_ap, clock)
            .await,
        Err(QueueError::TransitionRejected)
    ));

    for (site, job, observed) in [("3", 2, (99, 2)), ("4", 3, (1, 3)), ("1", 1, (2, 1))] {
        let ScheduledClaim::Recover(recovery) = queue
            .claim_scheduled(site, job, &request, || now, &WINDOW)
            .await?
        else {
            panic!("Expected to reclaim the legacy attempt for recovery")
        };
        queue
            .record_outcome(&recovery, observed, AttemptOutcome::Succeeded, clock)
            .await?;
        if job != 1 {
            assert!(matches!(
                queue.grant_permit(&store, &lease, 1, &FENCE, clock).await,
                Err(QueueError::TransitionRejected)
            ));
        }
    }
    assert_eq!(
        queue
            .grant_permit(&store, &lease, 1, &FENCE, clock)
            .await?
            .target_id(),
        1
    );
    let status = crate::executor::status(&pool, 1).await?.unwrap();
    assert_eq!(
        status.0,
        json!({"job_id": 1, "state": "done", "attempt": {"id": 1, "state": "succeeded"}})
    );
    Ok(())
}

#[tokio::test]
async fn retention_keeps_both_attempt_snapshots_and_prunes_unlinked_history() {
    let (_directory, service, store) = setup().await;
    let lease = admitted_claim(&service, &store, "[1]").await;
    let permit = service
        .queue
        .grant_permit(&store, &lease, 1, &FENCE, clock)
        .await
        .unwrap();
    let mut snapshots = Vec::new();
    for _ in 0..3 {
        snapshots.push(
            sqlx::query_scalar::<_, i64>(
                "INSERT INTO config_snapshots
             (device_id, captured_at, schema_version, config_hash, generation, ciphertext)
             VALUES (1, 1, 1, ?, 1, '') RETURNING id",
            )
            .bind("0".repeat(64))
            .fetch_one(service.pool())
            .await
            .unwrap(),
        );
    }
    let mut tx = service.pool().begin().await.unwrap();
    sqlx::query("UPDATE config_write_attempts SET pre_push_id = ?, pre_push_at = 1 WHERE id = ?")
        .bind(snapshots[0])
        .bind(permit.attempt_id())
        .execute(&mut *tx)
        .await
        .unwrap();
    assert!(!crate::executor::prepare_restore(&mut tx).await.unwrap());
    tx.commit().await.unwrap();
    service
        .queue
        .record_outcome(
            &lease,
            (1, permit.attempt_id()),
            AttemptOutcome::Succeeded,
            clock,
        )
        .await
        .unwrap();
    sqlx::query("UPDATE config_write_attempts SET post_push_id = ?, post_push_at = 1 WHERE id = ?")
        .bind(snapshots[1])
        .bind(permit.attempt_id())
        .execute(service.pool())
        .await
        .unwrap();

    assert_eq!(store.prune_config_snapshots(1, 2).await.unwrap(), 1);
    let retained = sqlx::query_scalar::<_, i64>("SELECT id FROM config_snapshots ORDER BY id")
        .fetch_all(service.pool())
        .await
        .unwrap();
    assert_eq!(retained, snapshots[..2]);
}

#[tokio::test]
async fn router_role_blocks_a_claimed_radio_write() {
    let (_directory, service, store) = setup().await;
    let lease = admitted_claim(&service, &store, "[2]").await;
    sqlx::query("UPDATE devices SET role = 'router', parent_device_id = NULL WHERE id = 2")
        .execute(service.pool())
        .await
        .unwrap();
    assert!(matches!(
        service
            .queue
            .grant_permit(&store, &lease, 2, &FENCE, clock)
            .await,
        Err(QueueError::TransitionRejected)
    ));
    assert_eq!(attempt_reservations(service.pool()).await, NO_ATTEMPTS);
}
