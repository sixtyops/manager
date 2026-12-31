use std::{
    convert::Infallible,
    env, fs,
    future::ready,
    path::Path,
    process::Command,
    time::{Duration, Instant},
};

use argon2::{Argon2, PasswordHasher, password_hash::SaltString};
use axum::{
    ServiceExt,
    body::{Body, to_bytes},
    extract::Request,
    http::StatusCode,
    response::Response,
};
use sha2::{Digest, Sha256};

use crate::{
    admission, auth,
    bootstrap::{
        inventory::{
            Inventory,
            observation::{PollFence, PollResult},
        },
        storage::Database,
    },
    queue::{
        AttemptOutcome, ClaimAudit, ClaimEvent, ClockReading, DispatchFence, Lease, LeaseRequest,
        Queue, QueueError, ScheduledClaim,
        windows::{ScheduleZone, WindowSettings},
    },
    read_contract::ReadError,
};

use super::*;
use crate::secrets::rotation::tests as rotation;

pub(super) fn checkpoint(phase: &str) {
    if env::var("MANAGER_TEST_RESTORE_EXIT").is_ok_and(|exit| exit == phase) {
        std::process::exit(73);
    }
}

async fn open(root: &Path) -> SecretStore {
    let database = Database::open(&root.join("data/manager.db")).await.unwrap();
    SecretStore::open(
        database.pool().clone(),
        root.join("keys"),
        root.join("backups"),
    )
    .await
    .unwrap()
}

async fn seed_admin(store: &SecretStore) {
    let salt = SaltString::encode_b64(&[7; 16]).unwrap();
    let hash = Argon2::default()
        .hash_password(b"fixture-password", &salt)
        .unwrap()
        .to_string();
    sqlx::query("INSERT INTO users (username, password_hash, role) VALUES ('admin', ?, 'admin')")
        .bind(hash)
        .execute(&store.database)
        .await
        .unwrap();
}

struct FixtureAudit;

impl ClaimAudit for FixtureAudit {
    fn record_claim(
        &self,
        _conn: &mut SqliteConnection,
        _event: ClaimEvent<'_>,
    ) -> impl Future<Output = sqlx::Result<()>> + Send {
        ready(Ok(()))
    }
}

async fn restore_fixture(store: &SecretStore, admin: &Admin) -> Zeroizing<String> {
    let key = store.setup(false).await.unwrap();
    store.verify(&key, admin).await.unwrap();
    seed_admin(store).await;
    store
        .stage_secret("radio", b"fixture-secret")
        .await
        .unwrap();
    store.verify_secret("radio", 1).await.unwrap();
    sqlx::raw_sql(
        "INSERT INTO settings VALUES ('schedule_enabled', 'true'), ('schedule_days', 'thu,fri'),
             ('schedule_start_hour', '0'), ('schedule_end_hour', '4'), ('timezone', 'UTC'),
             ('firmware_window_ramp_minutes', '[120]');
         INSERT INTO sites (id, name) VALUES (1, 'lab');
         INSERT INTO devices (id, ip, site_id, vendor, model, role, secret_id, secret_version)
             VALUES (1, '192.0.2.1', 1, 'tachyon', 'fixture', 'ap', 'radio', 1);",
    )
    .execute(&store.database)
    .await
    .unwrap();
    key
}

async fn insert_config_job(store: &SecretStore, request: &str, now: ClockReading) -> i64 {
    let mut tx = store.database.begin_with("BEGIN IMMEDIATE").await.unwrap();
    let job = Queue::<FixtureAudit>::insert_admitted(&mut tx, request, "1", now.utc_ms)
        .await
        .unwrap();
    sqlx::query(
        "INSERT INTO config_job_admission
             (job_id, actor_id, actor, request_id, intent_digest, intent_json, target_ids)
         VALUES (?, 1, 'operator', ?, X'01', '{}', '[1]')",
    )
    .bind(job)
    .bind(request)
    .execute(&mut *tx)
    .await
    .unwrap();
    let key_id: i64 = sqlx::query_scalar("INSERT INTO hardware_keys (user_id,credential_id,public_key_sec1,label) SELECT id,?,X'04','executor fixture' FROM users ORDER BY id LIMIT 1 RETURNING id")
        .bind(format!("activation-key-{job}").into_bytes())
        .fetch_one(&mut *tx)
        .await
        .unwrap();
    for offset in ["-1 day", "0 days", "+1 day", "+2 days"] {
        sqlx::query("INSERT INTO armed_grants (plan_digest,window_key,key_id,user_id,sign_count,armed_at,expires_at) VALUES ('01',(SELECT strftime('%Y-%m-%d', ? / 1000, 'unixepoch', ?)),?,(SELECT id FROM users ORDER BY id LIMIT 1),1,unixepoch(),unixepoch()+86400)")
            .bind(now.utc_ms)
            .bind(offset)
            .bind(key_id)
            .execute(&mut *tx)
            .await
            .unwrap();
    }
    tx.commit().await.unwrap();
    crate::config_preview::approval::approve_fixture_job(store, job, now.utc_ms).await;
    job
}

static WINDOW: WindowSettings<'static> = WindowSettings {
    enabled: true,
    zone: ScheduleZone::Named(jiff::tz::TimeZone::UTC),
    days: &[jiff::civil::Weekday::Thursday, jiff::civil::Weekday::Friday],
    start_hour: 0,
    end_hour: 4,
    ramp_minutes: &[120],
    ordinal: std::num::NonZeroUsize::MIN,
    stored_cutoff: None,
};

async fn claim(queue: &Queue<FixtureAudit>, job_id: i64, now: ClockReading) -> Lease {
    let request = LeaseRequest::new("worker", now, now.utc_ms + 60_000).unwrap();
    let ScheduledClaim::Ready { lease, .. } = queue
        .claim_scheduled("1", job_id, &request, || now, &WINDOW)
        .await
        .unwrap()
    else {
        panic!("Expected a ready claim")
    };
    lease
}

async fn fence(queue: &Queue<FixtureAudit>) -> DispatchFence<'static> {
    DispatchFence {
        ap_id: 1,
        intent_digest: &[1],
        restore_epoch: queue.restore_epoch().await.unwrap(),
    }
}

async fn fail_job(store: &SecretStore, queue: &Queue<FixtureAudit>, now: ClockReading) {
    let job = insert_config_job(store, "first", now).await;
    let lease = claim(queue, job, now).await;
    let permit = queue
        .grant_permit(store, &lease, 1, &fence(queue).await, || now)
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

fn window_clocks() -> (ClockReading, ClockReading) {
    let failed_window = ClockReading {
        utc_ms: "2020-12-10T01:00:00Z"
            .parse::<jiff::Timestamp>()
            .unwrap()
            .as_millisecond(),
        monotonic: Instant::now(),
    };
    let later_window = ClockReading {
        utc_ms: failed_window.utc_ms + 86_400_000,
        monotonic: failed_window.monotonic + Duration::from_hours(24),
    };
    (failed_window, later_window)
}

#[tokio::test]
async fn restore_refuses_pending_attempts_and_clears_resolved_history() {
    let root = tempfile::tempdir().unwrap();
    let store = open(root.path()).await;
    let admin = Admin::for_test();
    let key = restore_fixture(&store, &admin).await;
    store.export(11, admin.clone()).await.unwrap();

    let (now, _) = window_clocks();
    let queue = Queue::new(store.database.clone(), FixtureAudit, || now)
        .await
        .unwrap();
    let stale = fence(&queue).await;
    let job = insert_config_job(&store, "active", now).await;
    let lease = claim(&queue, job, now).await;
    let permit = queue
        .grant_permit(&store, &lease, 1, &stale, || now)
        .await
        .unwrap();
    store.export(12, admin.clone()).await.unwrap();
    assert!(matches!(
        store.activate(11, 13, Some(key.clone()), &admin).await,
        Err(RestoreError::ActiveAttempt)
    ));
    assert!(store.last_restore().await.unwrap().is_none());
    assert_eq!(
        crate::executor::status(&store.database, job)
            .await
            .unwrap()
            .unwrap()
            .0["attempt"]["id"],
        permit.attempt_id()
    );
    queue
        .record_outcome(
            &lease,
            (permit.target_id(), permit.attempt_id()),
            AttemptOutcome::Succeeded,
            || now,
        )
        .await
        .unwrap();

    assert!(matches!(
        store.activate(12, 13, Some(key.clone()), &admin).await,
        Err(RestoreError::InvalidBackup)
    ));
    store.export(14, admin.clone()).await.unwrap();
    store.activate(14, 13, Some(key), &admin).await.unwrap();
    assert!(
        crate::executor::status(&store.database, job)
            .await
            .unwrap()
            .is_none()
    );

    let job = insert_config_job(&store, "after-restore", now).await;
    let lease = claim(&queue, job, now).await;
    assert!(matches!(
        queue.grant_permit(&store, &lease, 1, &stale, || now).await,
        Err(QueueError::TransitionRejected)
    ));
    let fresh = fence(&queue).await;
    assert!(
        queue
            .grant_permit(&store, &lease, 1, &fresh, || now)
            .await
            .is_ok()
    );
}

#[tokio::test]
async fn delayed_readback_cannot_complete_replacement_attempt_after_restore() {
    let root = tempfile::tempdir().unwrap();
    let store = open(root.path()).await;
    let admin = Admin::for_test();
    let key = restore_fixture(&store, &admin).await;
    store.export(11, admin.clone()).await.unwrap();

    let (now, _) = window_clocks();
    let queue = Queue::new(store.database.clone(), FixtureAudit, || now)
        .await
        .unwrap();
    let job = insert_config_job(&store, "first", now).await;
    let lease = claim(&queue, job, now).await;
    let first = queue
        .grant_permit(&store, &lease, 1, &fence(&queue).await, || now)
        .await
        .unwrap();
    let mut replacement_attempt = None;
    let delayed = queue
        .reconcile_config(
            &lease,
            || now,
            async |target, attempt| {
                assert_eq!((target, attempt), (1, first.attempt_id()));
                assert!(
                    queue
                        .reconcile_config(
                            &lease,
                            || now,
                            async |_, _| Some(AttemptOutcome::Succeeded)
                        )
                        .await
                        .unwrap()
                );
                store.activate(11, 12, Some(key), &admin).await.unwrap();

                let replacement_job = insert_config_job(&store, "replacement", now).await;
                let replacement = claim(&queue, replacement_job, now).await;
                assert_eq!(replacement.job_id(), lease.job_id());
                assert_eq!(replacement.generation(), lease.generation());
                assert_eq!(replacement.expires_at(), lease.expires_at());
                let permit = queue
                    .grant_permit(&store, &replacement, target, &fence(&queue).await, || now)
                    .await
                    .unwrap();
                assert_ne!(permit.attempt_id(), attempt);
                replacement_attempt = Some(permit.attempt_id());
                Some(AttemptOutcome::Succeeded)
            },
        )
        .await;
    assert!(matches!(delayed, Err(QueueError::TransitionRejected)));

    let status = crate::executor::status(&store.database, job)
        .await
        .unwrap()
        .unwrap()
        .0;
    assert_eq!(status["state"], "dispatching");
    assert_eq!(status["attempt"]["state"], "recovery_pending");
    let replacement_attempt = replacement_attempt.unwrap();
    assert_eq!(status["attempt"]["id"], replacement_attempt);
    let unresolved: bool = sqlx::query_scalar(
        "SELECT outcome IS NULL AND finished_at IS NULL FROM config_write_attempts WHERE id = ?",
    )
    .bind(replacement_attempt)
    .fetch_one(&store.database)
    .await
    .unwrap();
    assert!(unresolved);
}

#[tokio::test]
async fn restore_keeps_unresolved_hold_in_failed_and_later_windows() {
    let root = tempfile::tempdir().unwrap();
    let store = open(root.path()).await;
    let admin = Admin::for_test();
    let key = restore_fixture(&store, &admin).await;
    store.export(11, admin.clone()).await.unwrap();
    let (failed_window, later_window) = window_clocks();
    let queue = Queue::new(store.database.clone(), FixtureAudit, || failed_window)
        .await
        .unwrap();
    fail_job(&store, &queue, failed_window).await;
    let failed_job = queue.job_id("config:first").await.unwrap().unwrap();
    let intent = serde_json::json!({
        "v": 1,
        "draft": {
            "scope": {"level": "ap", "id": "1"}, "apply_method": "live", "standard": {"channel": 11},
        },
        "approved_revision": {"draft": vec![0; 32], "plan": vec![0; 32], "cutoff": 1_607_572_800_000_i64},
    });
    sqlx::query("UPDATE config_job_admission SET intent_json = ? WHERE job_id = ?")
        .bind(intent.to_string())
        .bind(failed_job)
        .execute(&store.database)
        .await
        .unwrap();
    queue
        .enqueue("discarded", "1", failed_window.utc_ms)
        .await
        .unwrap();

    store.activate(11, 12, Some(key), &admin).await.unwrap();

    let retained: String =
        sqlx::query_scalar("SELECT intent_json FROM config_job_admission WHERE job_id = ?")
            .bind(failed_job)
            .fetch_one(&store.database)
            .await
            .unwrap();
    let retained: serde_json::Value = serde_json::from_str(&retained).unwrap();
    assert!(retained.get("v").is_none());
    assert!(retained.get("approved_revision").is_none());
    assert_eq!(retained["draft"]["standard"]["channel"], 11);
    assert_eq!(queue.job_id("discarded").await.unwrap(), None);
    let job = insert_config_job(&store, "after-restore", failed_window).await;
    for now in [failed_window, later_window] {
        crate::config_preview::approval::approve_fixture_job(&store, job, now.utc_ms).await;
        let lease = claim(&queue, job, now).await;
        assert!(matches!(
            queue
                .grant_permit(&store, &lease, 1, &fence(&queue).await, || now)
                .await,
            Err(QueueError::TransitionRejected)
        ));
    }
}

#[tokio::test]
async fn restore_keeps_resolved_hold_and_its_failed_window_closed() {
    let root = tempfile::tempdir().unwrap();
    let store = open(root.path()).await;
    let admin = Admin::for_test();
    let key = restore_fixture(&store, &admin).await;
    let (failed_window, later_window) = window_clocks();
    let queue = Queue::new(store.database.clone(), FixtureAudit, || failed_window)
        .await
        .unwrap();
    fail_job(&store, &queue, failed_window).await;
    store.export(11, admin.clone()).await.unwrap();
    sqlx::query("UPDATE config_failure_holds SET resolved_at = ?")
        .bind(failed_window.utc_ms)
        .execute(&store.database)
        .await
        .unwrap();

    store.activate(11, 12, Some(key), &admin).await.unwrap();

    let job = insert_config_job(&store, "after-restore", failed_window).await;
    let lease = claim(&queue, job, failed_window).await;
    assert!(matches!(
        queue
            .grant_permit(&store, &lease, 1, &fence(&queue).await, || failed_window)
            .await,
        Err(QueueError::TransitionRejected)
    ));
    crate::config_preview::approval::approve_fixture_job(&store, job, later_window.utc_ms).await;
    let lease = claim(&queue, job, later_window).await;
    assert!(
        queue
            .grant_permit(&store, &lease, 1, &fence(&queue).await, || later_window)
            .await
            .is_ok()
    );
}

async fn send_request(
    mut app: impl ServiceExt<Request, Response = Response, Error = Infallible>,
    request: Request,
) -> Response {
    app.call(request).await.unwrap()
}

#[tokio::test]
async fn restored_operator_can_reuse_a_retained_jobs_key() {
    let root = tempfile::tempdir().unwrap();
    let store = open(root.path()).await;
    let admin = Admin::for_test();
    let recovery_key = restore_fixture(&store, &admin).await;
    sqlx::query(
        "INSERT INTO users (id, username, password_hash, role)
         SELECT 2, 'restored-operator', password_hash, 'operator' FROM users WHERE username = 'admin'",
    )
    .execute(&store.database)
    .await
    .unwrap();
    store.export(11, admin.clone()).await.unwrap();
    sqlx::query("UPDATE users SET username = 'previous-operator' WHERE id = 2")
        .execute(&store.database)
        .await
        .unwrap();

    let (now, _) = window_clocks();
    let queue = Queue::new(store.database.clone(), FixtureAudit, || now)
        .await
        .unwrap();
    fail_job(&store, &queue, now).await;
    let failed_job = queue.job_id("config:first").await.unwrap().unwrap();
    drop(queue);
    let key = "fixture-operation";
    let intent = r#"{"site_id":"1","stages":["site"]}"#;
    sqlx::query(
        "UPDATE config_job_admission
         SET actor_id = 2, actor = 'previous-operator', key_digest = ?, intent_digest = ?, intent_json = ?
         WHERE job_id = ?",
    )
    .bind(Sha256::digest(key).as_slice())
    .bind(Sha256::digest(intent).as_slice())
    .bind(intent)
    .bind(failed_job)
    .execute(&store.database)
    .await
    .unwrap();

    store
        .activate(11, 12, Some(recovery_key), &admin)
        .await
        .unwrap();
    let session = "a".repeat(43);
    sqlx::query(
        "INSERT INTO sessions (token_hash, user_id, expires_at)
         SELECT ?, id, unixepoch() + 60 FROM users WHERE id = 2 AND username = 'restored-operator'",
    )
    .bind(Sha256::digest(&session).as_slice())
    .execute(&store.database)
    .await
    .unwrap();
    let service = admission::Service::open(&store.database).await.unwrap();
    let origin = "http://localhost";
    let app = auth::router(
        store.database.clone(),
        &origin.parse().unwrap(),
        false,
        crate::recovery::web::router(store.clone()),
        admission::router(service),
    );
    let response = send_request(
        app,
        Request::post("/api/config-jobs")
            .header("origin", origin)
            .header("cookie", format!("session_id={session}"))
            .header("content-type", "application/json")
            .header("idempotency-key", key)
            .body(Body::from(intent))
            .unwrap(),
    )
    .await;
    assert_eq!(response.status(), StatusCode::ACCEPTED);
    let body = to_bytes(response.into_body(), 1024).await.unwrap();
    let body: serde_json::Value = serde_json::from_slice(&body).unwrap();
    assert_ne!(body["job_id"].as_i64().unwrap(), failed_job);
}

#[tokio::test]
async fn restore_exit_child() {
    let Some(root) = env::var_os("MANAGER_TEST_RESTORE_ROOT") else {
        return;
    };
    let store = open(Path::new(&root)).await;
    let row = recovery_row(&mut store.database.acquire().await.unwrap())
        .await
        .unwrap()
        .unwrap();
    let key = files::read_slot(&store.key_dir, &row.key_slot)
        .await
        .unwrap();
    store
        .activate(11, 12, Some(key), &Admin::for_test())
        .await
        .unwrap();
}

/// Give a simulated pre-0049 backup the 0046 target table.
async fn legacy_family_targets(backup: &mut SqliteConnection) {
    sqlx::raw_sql(
        "ALTER TABLE devices DROP COLUMN poll_retry_after_ms;
         DROP TRIGGER password_rotation_locks_device_update;
         DROP TRIGGER password_rotation_locks_device_delete;
         DROP TRIGGER password_rotation_locks_secret_versions;
         DROP TABLE password_rotations;
         DROP TABLE password_kdf_versions;
         DROP TABLE password_kdf_seeds;",
    )
    .execute(&mut *backup)
    .await
    .unwrap();
    let legacy = include_str!("../../../migrations/0046_firmware_family_cadence.sql");
    let create = &legacy[..legacy.find(") STRICT;").unwrap() + ") STRICT;".len()];
    for sql in ["DROP TABLE firmware_family_targets", create] {
        sqlx::raw_sql(sql).execute(&mut *backup).await.unwrap();
    }
}

#[tokio::test]
#[expect(
    clippy::too_many_lines,
    reason = "One fixture walks each legacy backup version"
)]
async fn restore_reads_hostnames_and_snoozes_only_from_backups_that_have_them() {
    for version in [43, 44, 45, 46, 47] {
        let root = tempfile::tempdir().unwrap();
        let store = open(root.path()).await;
        let admin = Admin::for_test();
        let key = restore_fixture(&store, &admin).await;
        sqlx::raw_sql("UPDATE devices SET hostname = 'west-ridge', firmware_snooze_until=1234, firmware_snooze_reason='AP' WHERE id=1;
                UPDATE sites SET firmware_snooze_until=5678, firmware_snooze_reason='Site' WHERE id=1;")
            .execute(&store.database)
            .await
            .unwrap();
        store.export(11, admin.clone()).await.unwrap();
        let path = store.export_path(11).await.unwrap();
        let mut backup = SqliteConnection::connect_with(
            &sqlx::sqlite::SqliteConnectOptions::new().filename(path),
        )
        .await
        .unwrap();
        sqlx::raw_sql(
            "DROP TABLE ap_peer_hints;
             DROP VIEW firmware_success_times;
             DROP TABLE restored_firmware_successes;",
        )
        .execute(&mut backup)
        .await
        .unwrap();
        legacy_family_targets(&mut backup).await;
        if version < 47 {
            sqlx::raw_sql(
                "DROP VIEW active_firmware_snoozes;
                ALTER TABLE devices DROP COLUMN firmware_snooze_reason;
                ALTER TABLE devices DROP COLUMN firmware_snooze_until;
                ALTER TABLE sites DROP COLUMN firmware_snooze_reason;
                ALTER TABLE sites DROP COLUMN firmware_snooze_until;",
            )
            .execute(&mut backup)
            .await
            .unwrap();
            if version < 46 {
                sqlx::raw_sql(
                "DROP TABLE firmware_family_targets;
                 DROP INDEX firmware_attempts_last_success;
                 INSERT INTO settings VALUES ('firmware.target.tachyon.tna-30x',json_array(printf('%064x',1),json('true')));"
            ).execute(&mut backup).await.unwrap();
            }
            if version < 45 {
                sqlx::query("ALTER TABLE devices DROP COLUMN hostname")
                    .execute(&mut backup)
                    .await
                    .unwrap();
            }
            if version == 43 {
                sqlx::query("DELETE FROM device_roles WHERE role = 'switch'")
                    .execute(&mut backup)
                    .await
                    .unwrap();
            }
        }
        sqlx::query("DELETE FROM _sqlx_migrations WHERE version > ?")
            .bind(version)
            .execute(&mut backup)
            .await
            .unwrap();
        backup.close().await.unwrap();
        sqlx::query("DELETE FROM devices")
            .execute(&store.database)
            .await
            .unwrap();
        store.activate(11, 12, Some(key), &admin).await.unwrap();
        let hostname: Option<String> =
            sqlx::query_scalar("SELECT hostname FROM devices WHERE id = 1")
                .fetch_one(&store.database)
                .await
                .unwrap();
        assert_eq!(hostname.as_deref(), (version >= 45).then_some("west-ridge"));
        let migrated: bool = sqlx::query_scalar(
            "SELECT EXISTS(SELECT 1 FROM firmware_family_targets WHERE vendor='tachyon'
             AND family='tna-30x' AND pin=printf('%064x',1) AND allow_downgrade=1
             AND min_days_between_updates=0 AND security_override=0)",
        )
        .fetch_one(&store.database)
        .await
        .unwrap();
        assert_eq!(migrated, version < 46);
        let snoozes: (Option<i64>,Option<String>,Option<i64>,Option<String>) = sqlx::query_as(
            "SELECT d.firmware_snooze_until,d.firmware_snooze_reason,s.firmware_snooze_until,s.firmware_snooze_reason
             FROM devices d JOIN sites s ON d.site_id=s.id WHERE d.id=1")
            .fetch_one(&store.database).await.unwrap();
        assert_eq!(
            snoozes,
            if version >= 47 {
                (
                    Some(1234),
                    Some("AP".into()),
                    Some(5678),
                    Some("Site".into()),
                )
            } else {
                (None, None, None, None)
            }
        );
    }
}

#[tokio::test]
async fn restore_keeps_router_identity_and_requires_fresh_pin_approval() {
    let root = tempfile::tempdir().unwrap();
    let store = open(root.path()).await;
    let admin = Admin::for_test();
    let key = restore_fixture(&store, &admin).await;
    sqlx::query(
        "UPDATE devices SET role = 'router', vendor = 'unknown', model = 'unknown',
          verified_serial = 'router-fixture', pin_transport = 'ssh', pinned_fingerprint = zeroblob(32) WHERE id = 1",
    )
    .execute(&store.database)
    .await
    .unwrap();
    store.export(11, admin.clone()).await.unwrap();
    sqlx::query("DELETE FROM devices")
        .execute(&store.database)
        .await
        .unwrap();
    store.activate(11, 12, Some(key), &admin).await.unwrap();
    let restored: bool = sqlx::query_scalar(
        "SELECT role = 'router' AND parent_device_id IS NULL AND verified_serial = 'router-fixture'
          AND pin_transport = 'ssh' AND pinned_fingerprint IS NULL AND pending_fingerprint = zeroblob(32)
          FROM devices WHERE id = 1",
    )
    .fetch_one(&store.database)
    .await
    .unwrap();
    assert!(restored);
}

#[tokio::test]
async fn abrupt_restore_exit_reopens_the_committed_slot() {
    for (phase, restored) in [("slot", false), ("commit", true)] {
        let root = tempfile::tempdir().unwrap();
        let store = open(root.path()).await;
        let admin = Admin::for_test();
        let key = store.setup(false).await.unwrap();
        store.verify(&key, &admin).await.unwrap();
        seed_admin(&store).await;
        store
            .stage_secret("radio", b"fixture-secret")
            .await
            .unwrap();
        store.verify_secret("radio", 1).await.unwrap();
        sqlx::raw_sql(
            "INSERT INTO sites (id, name) VALUES (1, 'Restore test');
             INSERT INTO devices (id, ip, site_id, vendor, model, role, secret_id, secret_version,
                                  verified_serial, pinned_fingerprint, pin_approved_by, pin_approved_at)
                 VALUES (1, '192.0.2.1', 1, 'tachyon', 'Test', 'ap', 'radio', 1,
                         'radio-serial', zeroblob(32), 'test-admin', unixepoch());",
        )
        .execute(&store.database)
        .await
        .unwrap();
        store.export(11, admin.clone()).await.unwrap();
        sqlx::query(
            "UPDATE devices SET verified_serial = NULL, pinned_fingerprint = NULL,
                     pin_approved_by = NULL, pin_approved_at = NULL WHERE id = 1",
        )
        .execute(&store.database)
        .await
        .unwrap();
        store.rotate_recovery(5, &admin).await.unwrap();
        let old_slot = sqlx::query_scalar::<_, String>("SELECT key_slot FROM recovery_keyring")
            .fetch_one(&store.database)
            .await
            .unwrap();
        store.database.close().await;

        let output = Command::new(env::current_exe().unwrap())
            .args(["--exact", "recovery::activation::tests::restore_exit_child"])
            .env("MANAGER_TEST_RESTORE_ROOT", root.path())
            .env("MANAGER_TEST_RESTORE_EXIT", phase)
            .output()
            .unwrap();
        assert_eq!(output.status.code(), Some(73), "{output:?}");
        assert_eq!(fs::read_dir(&store.key_dir).unwrap().count(), 2);

        let reopened = open(root.path()).await;
        let row = recovery_row(&mut reopened.database.acquire().await.unwrap())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(row.generation, if restored { 1 } else { 2 });
        assert_eq!(row.key_slot == old_slot, !restored);
        assert_eq!(reopened.last_restore().await.unwrap().is_some(), restored);
        assert_eq!(fs::read_dir(&reopened.key_dir).unwrap().count(), 1);
        assert!(reopened.secret_for_device("radio", None).await.is_ok());
        let (serial, pending): (Option<String>, Option<Vec<u8>>) = sqlx::query_as(
            "SELECT verified_serial, pending_fingerprint FROM devices WHERE id = 1
               AND pinned_fingerprint IS NULL AND pin_approved_by IS NULL AND pin_approved_at IS NULL",
        )
        .fetch_one(&reopened.database)
        .await
        .unwrap();
        assert_eq!(serial.as_deref(), restored.then_some("radio-serial"));
        assert_eq!(pending, restored.then(|| vec![0; 32]));
        if restored {
            Inventory::new(reopened.clone(), tokio::sync::watch::channel(()).0)
                .approve_poll_pin(&admin, 1, &[0; 32], None)
                .await
                .unwrap();
            let approved: bool = sqlx::query_scalar(
                "SELECT pinned_fingerprint = zeroblob(32) AND pending_fingerprint IS NULL
                 AND pin_approved_by = 'test-admin' AND pin_approved_at IS NOT NULL
                 AND EXISTS (SELECT 1 FROM audit_events
                     WHERE action = 'device.pin_approved' AND target = '1' AND actor = 'test-admin')
                 FROM devices WHERE id = 1",
            )
            .fetch_one(&reopened.database)
            .await
            .unwrap();
            assert!(approved);
        }
    }
}

#[tokio::test]
async fn clean_host_restore_preserves_firmware_cadence_until_the_interval_elapses() {
    let root = tempfile::tempdir().unwrap();
    let source = open(&root.path().join("source")).await;
    let admin = Admin::for_test();
    let key = restore_fixture(&source, &admin).await;
    sqlx::raw_sql(
        "INSERT INTO firmware_family_targets (vendor, family, min_days_between_updates)
         VALUES ('tachyon', 'tna-30x', 7);
         INSERT INTO firmware_artifacts (sha256, filename, size)
         VALUES (printf('%064x',1), 'test.bin', 1);
         INSERT INTO firmware_attempts
             (device_id, artifact_sha256, model, starting_version, target_version, state, updated_at)
         VALUES (1, printf('%064x',1), 'TNA-301', '1.0', '2.0', 'succeeded', '2026-01-01T12:00:00.500Z'),
                (1, printf('%064x',1), 'TNA-301', '2.0', '3.0', 'failed', '2026-01-02T12:00:00.500Z');",
    )
    .execute(&source.database)
    .await
    .unwrap();

    let mut source = source;
    for destination in ["restored", "restored-again"] {
        source.export(11, admin.clone()).await.unwrap();
        let restored = open(&root.path().join(destination)).await;
        let upload = tempfile::NamedTempFile::new_in(&restored.backup_dir).unwrap();
        fs::copy(source.export_path(11).await.unwrap(), upload.path()).unwrap();
        *restored.upload.lock().await = Some((11, std::sync::Arc::new(upload.into_temp_path())));
        restored
            .activate(11, 12, Some(key.clone()), &admin)
            .await
            .unwrap();

        let (days, last): (i64, Option<String>) = sqlx::query_as(
            "SELECT min_days_between_updates,
                (SELECT max(last_success_at) FROM firmware_success_times WHERE device_id = 1)
             FROM firmware_family_targets WHERE vendor = 'tachyon' AND family = 'tna-30x'",
        )
        .fetch_one(&restored.database)
        .await
        .unwrap();
        let reason = |now: &str| {
            crate::firmware::cadence_reason(last.as_deref(), days, false, now.parse().unwrap())
        };
        assert!(reason("2026-01-08T12:00:00.499Z").is_some());
        assert!(reason("2026-01-08T12:00:00.500Z").is_none());
        source = restored;
    }
}

#[tokio::test]
async fn restore_keeps_firmware_checksums_and_clears_approvals_and_upload_markers() {
    let root = tempfile::tempdir().unwrap();
    let store = open(root.path()).await;
    let admin = Admin::for_test();
    let key = store.setup(false).await.unwrap();
    store.verify(&key, &admin).await.unwrap();
    seed_admin(&store).await;
    let digest = "a".repeat(64);
    sqlx::query(
        "INSERT INTO firmware_artifacts (sha256, filename, size) VALUES (?, 'test.bin', 1)",
    )
    .bind(&digest)
    .execute(&store.database)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO firmware_approvals (sha256, vendor, model, running_version, target_version)
         VALUES (?, 'tachyon', 'TNA-301', '1.12.3.55002', '1.15.1.55177')",
    )
    .bind(&digest)
    .execute(&store.database)
    .await
    .unwrap();
    sqlx::query("INSERT INTO firmware_pending_uploads (sha256) VALUES (?)")
        .bind("b".repeat(64))
        .execute(&store.database)
        .await
        .unwrap();
    sqlx::raw_sql(
        "INSERT INTO firmware_family_targets(vendor,family,pin,min_days_between_updates,security_override)
         VALUES ('tachyon','tna-30x',printf('%064x',1),90,1);
         INSERT INTO firmware_family_targets(vendor,family,pending_version,pending_checksum,
             pending_state,pending_error,pending_generation)
         VALUES ('tachyon','tns-100','1.2.3.4','abc','verify_failed','The vendor checksum changed.',3);
         INSERT INTO settings VALUES ('firmware.last_checked_at','100'),
            ('firmware.sync_failure_started_at','200'), ('firmware.sync_stale_alerted_at','300')",
    )
    .execute(&store.database)
    .await
    .unwrap();
    store.export(1, admin.clone()).await.unwrap();
    sqlx::query(
        "UPDATE firmware_family_targets SET min_days_between_updates=0,security_override=0",
    )
    .execute(&store.database)
    .await
    .unwrap();
    sqlx::query("INSERT INTO firmware_pending_uploads (sha256) VALUES (?)")
        .bind("c".repeat(64))
        .execute(&store.database)
        .await
        .unwrap();
    store.activate(1, 2, Some(key), &admin).await.unwrap();
    let restored = sqlx::query_as::<_, (String, String, i64)>(
        "SELECT sha256, filename, size FROM firmware_artifacts",
    )
    .fetch_one(&store.database)
    .await
    .unwrap();
    assert_eq!(restored, (digest, "test.bin".into(), 1));
    let approvals: i64 = sqlx::query_scalar("SELECT count(*) FROM firmware_approvals")
        .fetch_one(&store.database)
        .await
        .unwrap();
    assert_eq!(approvals, 0);
    let markers: i64 = sqlx::query_scalar("SELECT count(*) FROM firmware_pending_uploads")
        .fetch_one(&store.database)
        .await
        .unwrap();
    let sync_state: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM settings WHERE key IN ('firmware.last_checked_at',
          'firmware.sync_failure_started_at','firmware.sync_stale_alerted_at')",
    )
    .fetch_one(&store.database)
    .await
    .unwrap();
    assert_eq!(sync_state, 0);
    let policy: (i64,bool) = sqlx::query_as(
        "SELECT min_days_between_updates,security_override FROM firmware_family_targets WHERE vendor='tachyon' AND family='tna-30x'"
    ).fetch_one(&store.database).await.unwrap();
    assert_eq!(policy, (90, true));
    assert_eq!(markers, 0);
    // A restored pending pin downloads and verifies again under a new generation.
    let pending: (Option<String>, String, String, Option<String>, i64) = sqlx::query_as(
        "SELECT pin,pending_version,pending_state,pending_error,pending_generation
         FROM firmware_family_targets WHERE family='tns-100'",
    )
    .fetch_one(&store.database)
    .await
    .unwrap();
    assert_eq!(
        pending,
        (None, "1.2.3.4".into(), "downloading".into(), None, 4)
    );
}

#[tokio::test]
async fn old_poll_cannot_complete_restored_claim_with_reused_ids() {
    let root = tempfile::tempdir().unwrap();
    let store = open(root.path()).await;
    let admin = Admin::for_test();
    let key = store.setup(false).await.unwrap();
    store.verify(&key, &admin).await.unwrap();
    seed_admin(&store).await;
    store
        .stage_secret("radio", b"fixture-secret")
        .await
        .unwrap();
    sqlx::raw_sql(
        "INSERT INTO sites (id, name) VALUES (1, 'Restore test');
         INSERT INTO devices (id, ip, site_id, vendor, model, role, secret_id, secret_version)
             VALUES (1, '192.0.2.1', 1, 'tachyon', 'TNA-301', 'ap', 'radio', 1);",
    )
    .execute(&store.database)
    .await
    .unwrap();
    store.export(11, admin.clone()).await.unwrap();

    let now = ClockReading {
        utc_ms: jiff::Timestamp::now().as_millisecond(),
        monotonic: Instant::now(),
    };
    let queue = Queue::new(store.database.clone(), FixtureAudit, || now)
        .await
        .unwrap();
    let request = LeaseRequest::new("test-poll", now, now.utc_ms + 10_000).unwrap();
    let claim = || queue.claim_poll(1, 0, "1", &request, || now);
    let old = claim().await.unwrap().unwrap();
    store.activate(11, 12, Some(key), &admin).await.unwrap();
    let replacement = claim().await.unwrap().unwrap();
    assert_eq!(old.job_id(), replacement.job_id());
    assert_eq!(old.generation(), replacement.generation());

    let inventory = Inventory::new(store, tokio::sync::watch::channel(()).0);
    let fence = PollFence {
        device_id: 1,
        revision: 0,
        site_id: 1,
        ip: "192.0.2.1",
        secret_version: 1,
    };
    let at = now.utc_ms / 1000;
    assert!(
        !inventory
            .record_poll_status(
                &queue,
                &old,
                &fence,
                at,
                &PollResult::TrustPending([1; 32]),
                || now
            )
            .await
            .unwrap()
            .applied
    );
    assert!(
        inventory
            .record_poll_status(
                &queue,
                &replacement,
                &fence,
                at,
                &PollResult::Failed(ReadError::Transport),
                || now
            )
            .await
            .unwrap()
            .applied
    );
}

#[tokio::test]
async fn key_rotation_keeps_staged_new_and_retired_old() {
    let (_root, store) = rotation::fixture().await;
    let fence = store
        .stage_with_profile(&rotation::request(2), rotation::PROVEN)
        .await
        .unwrap();
    let password = rotation::staged_password(&store, 2).await;
    store.rotate_recovery(1, &Admin::for_test()).await.unwrap();
    assert_eq!(rotation::staged_password(&store, 2).await, password);
    assert_eq!(rotation::expected_password(&store, 1).await, password);
    store
        .mark_password_dispatched(&fence, "system")
        .await
        .unwrap();
    store
        .commit_password_cutover(&fence, "system")
        .await
        .unwrap();
    store.rotate_recovery(2, &Admin::for_test()).await.unwrap();

    let mut tx = store.database.begin().await.unwrap();
    let (active, keyring) = store.verified_keyring(&mut tx).await.unwrap();
    let (generation, token): (i64, String) = sqlx::query_as(
        "SELECT generation, ciphertext FROM secret_versions
         WHERE secret_id = 'radio' AND version = 1 AND state = 'retired'",
    )
    .fetch_one(&mut *tx)
    .await
    .unwrap();
    assert_eq!(generation, active);
    let old = crate::secrets::decrypt_secret(&keyring, "radio", 1, generation, &token).unwrap();
    assert!(String::from_utf8_lossy(&old).contains(rotation::OLD_MARKER));
}

#[tokio::test]
async fn restore_refuses_password_rotations_that_would_lose_a_candidate() {
    let (_root, store, key) = rotation::fixture_with_key().await;
    let admin = Admin::for_test();
    seed_admin(&store).await;
    store.export(11, admin.clone()).await.unwrap();
    let fence = store
        .stage_with_profile(&rotation::request(2), rotation::PROVEN)
        .await
        .unwrap();
    store.export(12, admin.clone()).await.unwrap();
    assert!(matches!(
        store.activate(11, 21, Some(key.clone()), &admin).await,
        Err(RestoreError::ActiveAttempt)
    ));
    store
        .mark_password_dispatched(&fence, "system")
        .await
        .unwrap();
    store
        .commit_password_cutover(&fence, "system")
        .await
        .unwrap();
    store.export(13, admin.clone()).await.unwrap();
    for (backup, operation) in [(12, 22), (11, 23)] {
        assert!(matches!(
            store
                .activate(backup, operation, Some(key.clone()), &admin)
                .await,
            Err(RestoreError::ActiveAttempt)
        ));
    }
    assert!(store.last_restore().await.unwrap().is_none());

    store.activate(13, 24, Some(key), &admin).await.unwrap();
    let kept: (i64, i64, i64, i64) = sqlx::query_as(
        "SELECT (SELECT count(*) FROM password_rotations WHERE state = 'succeeded'),
                (SELECT count(*) FROM password_kdf_seeds),
                (SELECT last_version FROM password_kdf_versions),
                (SELECT secret_version FROM devices WHERE id = 1)",
    )
    .fetch_one(&store.database)
    .await
    .unwrap();
    assert_eq!(kept, (1, 1, 1, 2));
    // Restore requires fresh pin approval and a fresh poll before a new rotation.
    sqlx::query(
        "UPDATE devices SET pinned_fingerprint = pending_fingerprint, pending_fingerprint = NULL,
             firmware_version = '1.12.3' WHERE id = 1",
    )
    .execute(&store.database)
    .await
    .unwrap();
    let next = store
        .stage_with_profile(
            &crate::secrets::rotation::RotationRequest {
                restore_epoch: 1,
                ..rotation::request(2)
            },
            rotation::PROVEN,
        )
        .await
        .unwrap();
    let versions: (Option<i64>, i64) =
        sqlx::query_as("SELECT old_version, new_version FROM password_rotations WHERE id = ?")
            .bind(next.id)
            .fetch_one(&store.database)
            .await
            .unwrap();
    assert_eq!(versions, (Some(1), 2));
}

#[tokio::test]
async fn restore_0050_backup_keeps_local_tuple_and_larger_counter() {
    let (_root, store, key, fence) = rotation::legacy_rotation_fixture().await;
    let admin = Admin::for_test();
    seed_admin(&store).await;
    store
        .mark_password_dispatched(&fence, "system")
        .await
        .unwrap();
    store
        .commit_password_cutover(&fence, "system")
        .await
        .unwrap();
    store.export(11, admin.clone()).await.unwrap();

    crate::bootstrap::storage::MIGRATIONS
        .run(&store.database)
        .await
        .unwrap();
    sqlx::query("UPDATE password_kdf_versions SET last_version = 5")
        .execute(&store.database)
        .await
        .unwrap();
    store.activate(11, 21, Some(key), &admin).await.unwrap();
    let rotation: (String, i64, i64, String) =
        sqlx::query_as("SELECT source, key_version, new_version, state FROM password_rotations")
            .fetch_one(&store.database)
            .await
            .unwrap();
    assert_eq!(rotation, ("local".into(), 1, 1, "succeeded".into()));
    let allocation: (String, i64, i64) =
        sqlx::query_as("SELECT source, key_version, last_version FROM password_kdf_versions")
            .fetch_one(&store.database)
            .await
            .unwrap();
    assert_eq!(allocation, ("local".into(), 1, 5));
    let current: serde_json::Value =
        serde_json::from_slice(&store.secret_for_device("radio", None).await.unwrap()).unwrap();
    assert_eq!(
        current["password"],
        rotation::expected_password(&store, 1).await
    );
}

#[tokio::test]
async fn restore_external_source_preserves_key_identity_and_burned_version() {
    let (_root, store, key) = rotation::fixture_with_key().await;
    let admin = Admin::for_test();
    seed_admin(&store).await;
    let source = rotation::TestTransit {
        store: &store,
        key_version: 3,
        fail: false,
        during_derive: None,
    };
    store.export(11, admin.clone()).await.unwrap();
    let fence = store
        .stage_with_source(&rotation::request(2), rotation::PROVEN, &source)
        .await
        .unwrap();
    store.export(12, admin.clone()).await.unwrap();
    assert!(matches!(
        store.activate(11, 21, Some(key.clone()), &admin).await,
        Err(RestoreError::ActiveAttempt)
    ));
    store
        .mark_password_dispatched(&fence, "system")
        .await
        .unwrap();
    store
        .commit_password_cutover(&fence, "system")
        .await
        .unwrap();
    let current = store.secret_for_device("radio", None).await.unwrap();
    store.export(13, admin.clone()).await.unwrap();
    let failing = rotation::TestTransit {
        fail: true,
        ..source
    };
    assert!(
        store
            .stage_with_source(&rotation::request(2), rotation::PROVEN, &failing)
            .await
            .is_err()
    );
    for (backup, operation) in [(12, 22), (11, 23)] {
        assert!(matches!(
            store
                .activate(backup, operation, Some(key.clone()), &admin)
                .await,
            Err(RestoreError::ActiveAttempt)
        ));
    }
    store.activate(13, 24, Some(key), &admin).await.unwrap();
    let tuple: (String, String, i64, i64, i64) = sqlx::query_as(
        "SELECT r.source, r.seed_id, r.key_version, r.new_version, a.last_version
         FROM password_rotations r JOIN password_kdf_versions a
           USING (source, seed_id, key_version, slot, purpose)",
    )
    .fetch_one(&store.database)
    .await
    .unwrap();
    assert_eq!(
        tuple,
        ("openbao_transit".into(), "kdf-admin".into(), 3, 1, 2)
    );
    assert_eq!(
        *store.secret_for_device("radio", None).await.unwrap(),
        *current
    );
}

#[tokio::test]
async fn restore_ignores_hardware_key_disable_and_preserves_pending_audit_events() {
    let root = tempfile::tempdir().unwrap();
    let store = open(root.path()).await;
    let admin = Admin::for_test();
    let key = restore_fixture(&store, &admin).await;
    store.export(21, admin.clone()).await.unwrap();
    let path = store.export_path(21).await.unwrap();

    // Tamper the backup settings table with a hardware-key disable and high syslog cursor.
    let mut backup =
        SqliteConnection::connect_with(&sqlx::sqlite::SqliteConnectOptions::new().filename(path))
            .await
            .unwrap();
    sqlx::raw_sql(
        "INSERT OR REPLACE INTO settings (key, value) VALUES
             ('arming.require_hardware_key', 'false'),
             ('audit_syslog_last_sent_id', '999999999');",
    )
    .execute(&mut backup)
    .await
    .unwrap();
    backup.close().await.unwrap();

    sqlx::raw_sql(
        "INSERT OR REPLACE INTO settings VALUES ('audit_syslog_last_sent_id', '0');
         INSERT INTO audit_events (action, request_id) VALUES ('security.pending', 'pending');",
    )
    .execute(&store.database)
    .await
    .unwrap();

    store.activate(21, 22, Some(key), &admin).await.unwrap();
    let mut conn = store.database.acquire().await.unwrap();
    assert!(
        crate::arming::require_hardware_key(&mut conn)
            .await
            .unwrap()
    );
    let syslog_cursor: Option<String> =
        sqlx::query_scalar("SELECT value FROM settings WHERE key = 'audit_syslog_last_sent_id'")
            .fetch_optional(&mut *conn)
            .await
            .unwrap();
    assert_eq!(syslog_cursor.as_deref(), Some("0"));
    let pending: Vec<String> = sqlx::query_scalar(
        "SELECT action FROM audit_events
         WHERE id > (SELECT value FROM settings WHERE key = 'audit_syslog_last_sent_id')
           AND action IN ('security.pending', 'recovery.restore_completed') ORDER BY id",
    )
    .fetch_all(&mut *conn)
    .await
    .unwrap();
    assert_eq!(pending, ["security.pending", "recovery.restore_completed"]);
}
