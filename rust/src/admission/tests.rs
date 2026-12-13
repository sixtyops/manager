#![allow(clippy::unwrap_used)]

use super::*;

#[path = "../executor/tests.rs"]
mod executor;

fn clock() -> ClockReading {
    ClockReading {
        utc_ms: 1_607_562_000_000,
        monotonic: Instant::now(),
    }
}

const WINDOW: WindowSettings<'static> = WindowSettings {
    enabled: true,
    zone: ScheduleZone::Named(jiff::tz::TimeZone::UTC),
    days: &[
        jiff::civil::Weekday::Wednesday,
        jiff::civil::Weekday::Thursday,
    ],
    start_hour: 22,
    end_hour: 4,
    ramp_minutes: &[120],
    ordinal: std::num::NonZeroUsize::MIN.saturating_add(1),
    stored_cutoff: None,
};

const FENCE: DispatchFence<'static> = DispatchFence {
    ap_id: 1,
    intent_digest: &[1],
    restore_epoch: 0,
};
use crate::{
    auth::Admin,
    bootstrap::storage::Database,
    config_preview::approval::approve_fixture_job,
    queue::{
        AttemptOutcome, DispatchFence, Lease, LeaseRequest, ScheduledClaim, Transition,
        windows::{ScheduleZone, WindowSettings},
    },
    recovery::SecretStore,
};

async fn setup() -> (tempfile::TempDir, Service, SecretStore) {
    let directory = tempfile::tempdir().unwrap();
    let database = Database::open(&directory.path().join("data/manager.db"))
        .await
        .unwrap();
    let service = Service::open(database.pool()).await.unwrap();
    sqlx::raw_sql(
        "INSERT INTO settings VALUES ('schedule_enabled', 'true'), ('schedule_days', 'wed,thu'),
             ('schedule_start_hour', '22'), ('schedule_end_hour', '4'), ('timezone', 'UTC'),
             ('firmware_window_ramp_minutes', '[120]');
         INSERT INTO users (id, username, password_hash, role) VALUES (1, 'test-admin', 'fixture', 'admin');
         INSERT INTO sites (id, name) VALUES (1, 'lab');
         INSERT INTO secret_versions VALUES ('fixture', 1, 'verified', 1, 'fixture'),
                                            ('fixture-2', 1, 'verified', 1, 'fixture');
         INSERT INTO devices (id, ip, site_id, vendor, model, role, parent_device_id,
                              secret_id, secret_version)
         VALUES (1, '192.0.2.1', 1, 'tachyon', 'fixture', 'ap', NULL, 'fixture', 1),
                (2, '192.0.2.2', 1, 'tachyon', 'fixture', 'cpe', 1, 'fixture-2', 1);",
    )
    .execute(service.pool())
    .await
    .unwrap();
    let store = SecretStore::open(
        database.pool().clone(),
        directory.path().join("keys"),
        directory.path().join("backups"),
    )
    .await
    .unwrap();
    (directory, service, store)
}

async fn admitted_claim(service: &Service, store: &SecretStore, targets: &str) -> Lease {
    let job = insert_job(service, "request", targets).await;
    approve_fixture_job(store, job, clock().utc_ms).await;
    claim(service).await
}

async fn insert_job(service: &Service, request: &str, targets: &str) -> i64 {
    let now = clock();
    let mut tx = service.pool().begin_with("BEGIN IMMEDIATE").await.unwrap();
    let id = Queue::<ClaimWriter>::insert_admitted(&mut tx, request, "1", now.utc_ms)
        .await
        .unwrap();
    sqlx::query(
        "INSERT INTO config_job_admission
         (job_id, actor_id, actor, request_id, intent_digest, intent_json, target_ids)
         VALUES (?, 1, 'test-operator', ?, X'01', '{\"site_id\":\"1\",\"stages\":[\"site\"]}', ?)",
    )
    .bind(id)
    .bind(request)
    .bind(targets)
    .execute(&mut *tx)
    .await
    .unwrap();
    let key_id: i64 = sqlx::query_scalar("INSERT INTO hardware_keys (user_id,credential_id,public_key_sec1,label) SELECT id,?,X'04','executor fixture' FROM users WHERE id=1 RETURNING id")
        .bind(format!("executor-key-{id}").into_bytes())
        .fetch_one(&mut *tx)
        .await
        .unwrap();
    for window in ["2020-12-09", "2020-12-10", "2020-12-11", "2020-12-12"] {
        sqlx::query("INSERT INTO armed_grants (plan_digest,window_key,key_id,user_id,sign_count,armed_at,expires_at) VALUES ('01',?,?,1,1,unixepoch(),unixepoch()+86400)")
            .bind(window)
            .bind(key_id)
            .execute(&mut *tx)
            .await
            .unwrap();
    }
    tx.commit().await.unwrap();
    id
}

async fn claim(service: &Service) -> Lease {
    let job_id = sqlx::query_scalar(
        "SELECT id FROM queue_jobs WHERE state IN ('claimed', 'queued') ORDER BY state = 'queued', id LIMIT 1",
    )
    .fetch_one(service.pool())
    .await
    .unwrap();
    overnight_claim(service, job_id, clock()).await
}

async fn state(service: &Service, lease: &Lease) -> String {
    sqlx::query_scalar("SELECT state FROM queue_jobs WHERE id = ?")
        .bind(lease.job_id())
        .fetch_one(service.pool())
        .await
        .unwrap()
}

#[tokio::test]
async fn normalized_device_and_site_intent_survives_reopen() {
    let (directory, service, _store) = setup().await;
    for input in [
        json!({"device_id": 1, "changes": {"ntp": "192.0.2.10", "dns": "192.0.2.11"}}),
        json!({"site_id": 1, "stages": ["cpe", "ap"]}),
    ] {
        let response = admit(
            State(service.clone()),
            Extension(InventoryActor::for_test()),
            HeaderMap::new(),
            Json(serde_json::from_value(input).unwrap()),
        )
        .await
        .unwrap()
        .into_response();
        assert_eq!(response.status(), StatusCode::ACCEPTED);
    }
    service.pool().close().await;

    let reopened = Database::open(&directory.path().join("data/manager.db"))
        .await
        .unwrap();
    let stored: Vec<String> =
        sqlx::query_scalar("SELECT intent_json FROM config_job_admission ORDER BY job_id")
            .fetch_all(reopened.pool())
            .await
            .unwrap();
    let intents: Vec<Value> = stored
        .iter()
        .map(|intent| serde_json::from_str(intent).unwrap())
        .collect();
    assert_eq!(
        intents,
        [
            json!({"device_id": "1", "changes": {"ntp": "192.0.2.10", "dns": "192.0.2.11"}}),
            json!({"site_id": "1", "stages": ["cpe", "ap"]}),
        ]
    );
}

#[tokio::test]
async fn stop_racing_permit_serializes_dispatch_and_blocks_all_later_grants() {
    let (_directory, service, store) = setup().await;
    let lease = admitted_claim(&service, &store, "[1]").await;
    let admin = Admin::for_test();
    let (stopped, permit) = tokio::join!(
        stop::update(service.pool(), &admin, true, Some("maintenance")),
        service.queue.grant_permit(&store, &lease, 1, &FENCE, clock),
    );
    stopped.unwrap();
    assert!(permit.is_ok() || matches!(permit, Err(QueueError::TransitionRejected)));
    assert!(matches!(
        service
            .queue
            .grant_permit(&store, &lease, 1, &FENCE, clock)
            .await,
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
    let (_directory, service, store) = setup().await;
    let lease = admitted_claim(&service, &store, "[]").await;
    assert!(matches!(
        service
            .queue
            .grant_permit(&store, &lease, 1, &FENCE, clock)
            .await,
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
async fn configuration_write_cannot_bypass_admission_or_permits() {
    let (_directory, service, store) = setup().await;
    assert!(matches!(
        service
            .queue
            .enqueue("config:request", "1", clock().utc_ms)
            .await,
        Err(QueueError::AdmissionRequired)
    ));
    assert_eq!(service.queue.job_id("config:request").await.unwrap(), None);
    service
        .queue
        .enqueue("poll:fixture", "1", clock().utc_ms)
        .await
        .unwrap();
    let lease = claim(&service).await;
    assert!(matches!(
        service
            .queue
            .grant_permit(&store, &lease, 1, &FENCE, clock)
            .await,
        Err(QueueError::TransitionRejected)
    ));
    service
        .queue
        .transition(&lease, clock, Transition::Complete)
        .await
        .unwrap();
    let admitted = admitted_claim(&service, &store, "[1]").await;
    for transition in [
        Transition::RecordDispatch,
        Transition::Complete,
        Transition::Fail,
    ] {
        assert!(matches!(
            service.queue.transition(&admitted, clock, transition).await,
            Err(QueueError::TransitionRejected)
        ));
    }
    assert_eq!(state(&service, &admitted).await, "claimed");
    let _permit = service
        .queue
        .grant_permit(&store, &admitted, 1, &FENCE, clock)
        .await
        .unwrap();
}

#[tokio::test]
async fn stop_before_permit_rejects_even_a_live_eligible_claim() {
    let (_directory, service, store) = setup().await;
    let lease = admitted_claim(&service, &store, "[1]").await;
    stop::update(
        service.pool(),
        &Admin::for_test(),
        true,
        Some("maintenance"),
    )
    .await
    .unwrap();
    assert_eq!(state(&service, &lease).await, "held");

    // Restore an eligible claim in the fixture to isolate the permit's Stop check.
    sqlx::query("UPDATE queue_jobs SET state = 'queued' WHERE id = ?")
        .bind(lease.job_id())
        .execute(service.pool())
        .await
        .unwrap();
    let lease = claim(&service).await;
    assert!(matches!(
        service
            .queue
            .grant_permit(&store, &lease, 1, &FENCE, clock)
            .await,
        Err(QueueError::TransitionRejected)
    ));
    let starts: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM audit_events WHERE json_extract(detail_json, '$.result') = 'started'",
    )
    .fetch_one(service.pool())
    .await
    .unwrap();
    assert_eq!(starts, 0);
    stop::update(service.pool(), &Admin::for_test(), false, None)
        .await
        .unwrap();
    // Global Stop revoked the pre-Stop grants; arm fresh grants so the
    // permit check isolates Stop state, not grant revocation.
    for window in ["2020-12-09", "2020-12-10", "2020-12-11", "2020-12-12"] {
        sqlx::query(
            "INSERT INTO armed_grants (plan_digest,window_key,key_id,user_id,sign_count,armed_at,expires_at) \
             VALUES ('01',?,(SELECT id FROM hardware_keys ORDER BY id LIMIT 1),1,1,unixepoch(),unixepoch()+86400)",
        )
        .bind(window)
        .execute(service.pool())
        .await
        .unwrap();
    }
    let _permit = service
        .queue
        .grant_permit(&store, &lease, 1, &FENCE, clock)
        .await
        .unwrap();
}

#[tokio::test]
async fn permit_before_stop_completes_with_its_result_audit() {
    let (_directory, service, store) = setup().await;
    let lease = admitted_claim(&service, &store, "[1]").await;
    let permit = service
        .queue
        .grant_permit(&store, &lease, 1, &FENCE, clock)
        .await
        .unwrap();
    stop::update(
        service.pool(),
        &Admin::for_test(),
        true,
        Some("maintenance"),
    )
    .await
    .unwrap();
    assert_eq!(state(&service, &lease).await, "dispatching");
    assert!(matches!(
        service
            .queue
            .transition(&lease, clock, Transition::Complete)
            .await,
        Err(QueueError::TransitionRejected)
    ));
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
    assert_eq!(state(&service, &lease).await, "done");
    let ordered: bool = sqlx::query_scalar(
        "SELECT EXISTS (SELECT 1 FROM audit_events r
         JOIN audit_events s ON s.id = json_extract(r.detail_json, '$.attempt_id')
         JOIN audit_events stop ON stop.action = 'stop'
         WHERE s.id < stop.id AND stop.id < r.id AND s.target = r.target
           AND s.actor = r.actor AND s.request_id = r.request_id
           AND json_extract(s.detail_json, '$.result') = 'started'
           AND json_extract(r.detail_json, '$.result') = 'result'
           AND json_extract(r.detail_json, '$.outcome') = 'succeeded'
           AND json_extract(r.detail_json, '$.target_id') = 1)",
    )
    .fetch_one(service.pool())
    .await
    .unwrap();
    assert!(ordered);
}

#[tokio::test]
async fn permit_audit_failure_rolls_back_dispatch_intent() {
    let (_directory, service, store) = setup().await;
    let lease = admitted_claim(&service, &store, "[1]").await;
    sqlx::query(
        "CREATE TRIGGER reject_start BEFORE INSERT ON audit_events WHEN NEW.action = 'write'
         BEGIN SELECT RAISE(ABORT, 'audit unavailable'); END",
    )
    .execute(service.pool())
    .await
    .unwrap();
    assert!(matches!(
        service
            .queue
            .grant_permit(&store, &lease, 1, &FENCE, clock)
            .await,
        Err(QueueError::Storage(_))
    ));
    assert_eq!(state(&service, &lease).await, "claimed");
    sqlx::query("DROP TRIGGER reject_start")
        .execute(service.pool())
        .await
        .unwrap();
    let permit = service
        .queue
        .grant_permit(&store, &lease, 1, &FENCE, clock)
        .await
        .unwrap();
    assert_eq!((permit.job_id(), permit.target_id()), (lease.job_id(), 1));
    assert!(matches!(
        service
            .queue
            .grant_permit(&store, &lease, 1, &FENCE, clock)
            .await,
        Err(QueueError::TransitionRejected)
    ));
}

#[tokio::test]
async fn stop_holds_remaining_targets_after_an_attempt_finishes() {
    let (_directory, service, store) = setup().await;
    let lease = admitted_claim(&service, &store, "[1,2]").await;
    let permit = service
        .queue
        .grant_permit(&store, &lease, 1, &FENCE, clock)
        .await
        .unwrap();
    stop::update(
        service.pool(),
        &Admin::for_test(),
        true,
        Some("maintenance"),
    )
    .await
    .unwrap();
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
    assert_eq!(state(&service, &lease).await, "held");
    let now = clock();
    let request = LeaseRequest::new("worker", now, now.utc_ms + 60_000).unwrap();
    assert!(
        service
            .queue
            .claim("1", &request, clock)
            .await
            .unwrap()
            .is_none()
    );
}

#[tokio::test]
async fn result_audit_failure_preserves_the_fence_and_pending_attempt() {
    let (_directory, service, store) = setup().await;
    let lease = admitted_claim(&service, &store, "[1,2]").await;
    let permit = service
        .queue
        .grant_permit(&store, &lease, 1, &FENCE, clock)
        .await
        .unwrap();
    sqlx::query(
        "CREATE TRIGGER reject_result BEFORE INSERT ON audit_events
         WHEN json_extract(NEW.detail_json, '$.result') = 'result'
         BEGIN SELECT RAISE(ABORT, 'audit unavailable'); END",
    )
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
        Err(QueueError::Storage(_))
    ));
    assert_eq!(state(&service, &lease).await, "dispatching");
    let holds: i64 = sqlx::query_scalar("SELECT count(*) FROM config_failure_holds")
        .fetch_one(service.pool())
        .await
        .unwrap();
    assert_eq!(holds, 0);
    let pending: (i64, i64, String) = sqlx::query_as(
        "SELECT l.generation, a.dispatch_target_id, a.target_ids FROM config_job_admission a
         JOIN queue_site_leases l ON l.job_id = a.job_id WHERE a.job_id = ?",
    )
    .bind(lease.job_id())
    .fetch_one(service.pool())
    .await
    .unwrap();
    assert_eq!(pending, (lease.generation(), 1, "[1,2]".into()));
    sqlx::query("DROP TRIGGER reject_result")
        .execute(service.pool())
        .await
        .unwrap();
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
    let next = claim(&service).await;
    assert_eq!(next.job_id(), lease.job_id());
    assert!(matches!(
        service
            .queue
            .grant_permit(&store, &next, 1, &FENCE, clock)
            .await,
        Err(QueueError::TransitionRejected)
    ));
    let next_permit = service
        .queue
        .grant_permit(&store, &next, 2, &FENCE, clock)
        .await
        .unwrap();
    assert!(matches!(
        service
            .queue
            .record_outcome(
                &lease,
                (permit.target_id(), permit.attempt_id()),
                AttemptOutcome::Succeeded,
                clock
            )
            .await,
        Err(QueueError::TransitionRejected)
    ));
    service
        .queue
        .record_outcome(
            &next,
            (next_permit.target_id(), next_permit.attempt_id()),
            AttemptOutcome::Failed,
            clock,
        )
        .await
        .unwrap();
    assert_eq!(state(&service, &next).await, "failed");
}

async fn overnight_claim(service: &Service, job_id: i64, now: ClockReading) -> Lease {
    let request = LeaseRequest::new("worker", now, now.utc_ms + 60_000).unwrap();
    let ScheduledClaim::Ready { lease, .. } = service
        .queue
        .claim_scheduled("1", job_id, &request, || now, &WINDOW)
        .await
        .unwrap()
    else {
        panic!("Expected a scheduled claim")
    };
    lease
}

async fn assert_failure_hold_resolves_once(pool: &SqlitePool, hold_id: i64) {
    let admin = Admin::for_test();
    for attempt in [admin.clone(), Admin::for_test()] {
        let status = failure_hold::resolve(State(pool.clone()), Extension(attempt), Path(hold_id))
            .await
            .unwrap();
        assert_eq!(status, StatusCode::NO_CONTENT);
        let resolved_at: Option<i64> =
            sqlx::query_scalar("SELECT resolved_at FROM config_failure_holds WHERE id = ?")
                .bind(hold_id)
                .fetch_one(pool)
                .await
                .unwrap();
        assert!(resolved_at.is_some());
    }
    let events: Vec<(String, String, String, String)> = sqlx::query_as(
        "SELECT actor, request_id, target, json_extract(detail_json, '$.result')
         FROM audit_events WHERE action = 'failure_hold.resolved'",
    )
    .fetch_all(pool)
    .await
    .unwrap();
    assert_eq!(
        events,
        [(
            admin.username().into(),
            admin.request_id().into(),
            hold_id.to_string(),
            "cleared".into(),
        )]
    );
}

async fn fail_config_attempt(service: &Service, store: &SecretStore, job: i64, now: ClockReading) {
    approve_fixture_job(store, job, now.utc_ms).await;
    let lease = overnight_claim(service, job, now).await;
    let queue = &service.queue;
    let permit = queue
        .grant_permit(store, &lease, 1, &FENCE, || now)
        .await
        .unwrap();
    queue
        .record_outcome(
            &lease,
            (permit.target_id(), permit.attempt_id()),
            AttemptOutcome::Failed,
            || now,
        )
        .await
        .unwrap();
}

#[tokio::test]
async fn failed_window_stays_closed_and_later_window_requires_resolution_after_restart() {
    let (directory, service, store) = setup().await;
    let first = insert_job(&service, "first", "[1]").await;
    let next = insert_job(&service, "next", "[2]").await;
    let now = |instant: &str| ClockReading {
        utc_ms: instant.parse::<jiff::Timestamp>().unwrap().as_millisecond(),
        monotonic: Instant::now(),
    };
    let failed_window = now("2020-12-10T01:00:00Z");
    fail_config_attempt(&service, &store, first, failed_window).await;
    let hold: (i64, String, i64, i64, i64, i64, String) = sqlx::query_as(
        "SELECT id, window_start_date, window_cutoff_at, job_id, device_id, failed_at, failure_code
         FROM config_failure_holds WHERE resolved_at IS NULL",
    )
    .fetch_one(service.pool())
    .await
    .unwrap();
    assert_eq!(
        hold,
        (
            1,
            "2020-12-09".into(),
            now("2020-12-10T03:45:00Z").utc_ms,
            first,
            1,
            failed_window.utc_ms,
            "attempt_failed".into()
        )
    );
    let mut conn = service.pool().acquire().await.unwrap();
    assert!(!stop::stopped(&mut conn).await.unwrap());
    drop(conn);
    approve_fixture_job(&store, next, failed_window.utc_ms).await;
    let lease = overnight_claim(&service, next, failed_window).await;
    assert!(matches!(
        service
            .queue
            .grant_permit(&store, &lease, 2, &FENCE, || failed_window)
            .await,
        Err(QueueError::TransitionRejected)
    ));
    drop(service);

    let database = Database::open(&directory.path().join("data/manager.db"))
        .await
        .unwrap();
    let service = Service::open(database.pool()).await.unwrap();
    let retry = now("2020-12-10T01:05:00Z");
    approve_fixture_job(&store, next, retry.utc_ms).await;
    let lease = overnight_claim(&service, next, retry).await;
    assert!(matches!(
        service
            .queue
            .grant_permit(&store, &lease, 2, &FENCE, || retry)
            .await,
        Err(QueueError::TransitionRejected)
    ));
    let later = ClockReading {
        monotonic: retry.monotonic + Duration::from_secs(61),
        ..now("2020-12-10T22:00:00Z")
    };
    approve_fixture_job(&store, next, later.utc_ms).await;
    let later_claim = overnight_claim(&service, next, later).await;
    assert!(matches!(
        service
            .queue
            .grant_permit(&store, &later_claim, 2, &FENCE, || later)
            .await,
        Err(QueueError::TransitionRejected)
    ));
    assert_failure_hold_resolves_once(service.pool(), hold.0).await;

    // Use a fresh claim in the failed window to isolate the hold from lease expiry.
    let retry = ClockReading {
        monotonic: later.monotonic + Duration::from_secs(61),
        ..retry
    };
    approve_fixture_job(&store, next, retry.utc_ms).await;
    let lease = overnight_claim(&service, next, retry).await;
    assert!(matches!(
        service
            .queue
            .grant_permit(&store, &lease, 2, &FENCE, || retry)
            .await,
        Err(QueueError::TransitionRejected)
    ));
    let later = ClockReading {
        monotonic: retry.monotonic + Duration::from_secs(61),
        ..later
    };
    approve_fixture_job(&store, next, later.utc_ms).await;
    let lease = overnight_claim(&service, next, later).await;
    assert!(
        service
            .queue
            .grant_permit(&store, &lease, 2, &FENCE, || later)
            .await
            .is_ok()
    );
}

#[tokio::test]
async fn job_revision_coalesces_commits_and_ignores_key_replay() {
    let (_directory, service, _store) = setup().await;
    let mut revision = service.job_revision.subscribe();
    for key in ["first", "latest"] {
        let mut headers = HeaderMap::new();
        headers.insert("idempotency-key", key.parse().unwrap());
        admit(
            State(service.clone()),
            Extension(InventoryActor::for_test()),
            headers,
            Json(serde_json::from_value(json!({"site_id": 1, "stages": ["site"]})).unwrap()),
        )
        .await
        .unwrap();
    }
    assert!(revision.has_changed().unwrap());
    drop(revision.borrow_and_update());
    let (id, event) = active_job(service.pool(), None).await.unwrap().unwrap();
    assert_eq!(id, 2);
    assert_eq!(
        event,
        json!({
            "type": "job_started",
            "job_id": id,
            "device_count": 2,
            "firmware_names": [],
            "ap_cpe_map": {"192.0.2.1": ["192.0.2.2"]},
            "device_roles": {"192.0.2.1": "ap", "192.0.2.2": "cpe"},
            "device_parent": {"192.0.2.2": "192.0.2.1"},
            "bank_mode": "single",
        }),
    );
    let mut headers = HeaderMap::new();
    headers.insert("idempotency-key", "latest".parse().unwrap());
    admit(
        State(service.clone()),
        Extension(InventoryActor::for_test()),
        headers,
        Json(serde_json::from_value(json!({"site_id": 1, "stages": ["site"]})).unwrap()),
    )
    .await
    .unwrap();
    assert!(!revision.has_changed().unwrap());
    assert_eq!(active_job(service.pool(), Some(id)).await.unwrap(), None);
}

#[tokio::test]
async fn crossing_cutoff_during_approval_revalidation_records_no_attempt() {
    let (_directory, service, store) = setup().await;
    let lease = admitted_claim(&service, &store, "[1]").await;
    let before = clock();
    let after = ClockReading {
        utc_ms: "2020-12-10T04:00:00Z"
            .parse::<jiff::Timestamp>()
            .unwrap()
            .as_millisecond(),
        ..before
    };
    let reads = std::cell::Cell::new(0);
    assert!(matches!(
        service
            .queue
            .grant_permit(&store, &lease, 1, &FENCE, || {
                let count = reads.get();
                reads.set(count + 1);
                if count == 0 { before } else { after }
            })
            .await,
        Err(QueueError::TransitionRejected)
    ));
    assert_eq!(reads.get(), 2);
    let attempts: i64 = sqlx::query_scalar("SELECT count(*) FROM config_write_attempts")
        .fetch_one(service.pool())
        .await
        .unwrap();
    assert_eq!(attempts, 0);
}

#[tokio::test]
async fn approved_lost_ack_allows_retry_only_after_readback_proves_no_effect() {
    let (_directory, service, store) = setup().await;
    let lease = admitted_claim(&service, &store, "[1]").await;
    let mut attempts = Vec::new();
    assert!(
        !service
            .queue
            .dispatch_config(&store, &lease, 1, &FENCE, clock, async |permit| {
                assert!(store.slot_readers.try_write().is_ok());
                attempts.push(permit.attempt_id());
                false
            })
            .await
            .unwrap()
    );
    assert_eq!(state(&service, &lease).await, "dispatching");
    assert!(matches!(
        service
            .queue
            .grant_permit(&store, &lease, 1, &FENCE, clock)
            .await,
        Err(QueueError::TransitionRejected)
    ));
    assert!(
        service
            .queue
            .reconcile_config(&lease, clock, async |target, attempt| {
                assert_eq!((target, attempt), (1, attempts[0]));
                Some(AttemptOutcome::NoEffect)
            })
            .await
            .unwrap()
    );

    let retry = claim(&service).await;
    assert!(
        service
            .queue
            .dispatch_config(&store, &retry, 1, &FENCE, clock, async |permit| {
                attempts.push(permit.attempt_id());
                true
            })
            .await
            .unwrap()
    );
    assert!(attempts[1] > attempts[0]);
    assert!(
        service
            .queue
            .reconcile_config(&retry, clock, async |target, attempt| {
                assert_eq!((target, attempt), (1, attempts[1]));
                Some(AttemptOutcome::Succeeded)
            })
            .await
            .unwrap()
    );
    let outcomes: Vec<(i64, String)> =
        sqlx::query_as("SELECT id, outcome FROM config_write_attempts ORDER BY id")
            .fetch_all(service.pool())
            .await
            .unwrap();
    assert_eq!(
        outcomes,
        [
            (attempts[0], "no_effect".into()),
            (attempts[1], "succeeded".into())
        ]
    );
    assert_eq!(state(&service, &retry).await, "done");
}

#[tokio::test]
async fn changed_firmware_blocks_a_previously_approved_permit() {
    let (_directory, service, store) = setup().await;
    let lease = admitted_claim(&service, &store, "[1]").await;
    sqlx::query("UPDATE devices SET firmware_version = 'new-firmware' WHERE id = 1")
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
    assert_eq!(state(&service, &lease).await, "held");
    let attempts: i64 = sqlx::query_scalar("SELECT count(*) FROM config_write_attempts")
        .fetch_one(service.pool())
        .await
        .unwrap();
    assert_eq!(attempts, 0);
}

#[tokio::test]
async fn router_excluded_from_radio_targets() {
    let (_directory, service, _store) = setup().await;
    let mut conn = service.pool().acquire().await.unwrap();
    sqlx::query("UPDATE devices SET role = 'router', parent_device_id = NULL WHERE id = 2")
        .execute(&mut *conn)
        .await
        .unwrap();
    let single = Intent::Device {
        device_id: Id::Number(2),
        changes: Map::new(),
    };
    assert_eq!(single.targets(&mut conn).await.unwrap().1, "[]");
    for stage in ["site", "fleet"] {
        let site = Intent::Site {
            site_id: Id::Number(1),
            stages: vec![stage.to_owned()],
        };
        assert_eq!(site.targets(&mut conn).await.unwrap().1, "[1]");
    }
}
