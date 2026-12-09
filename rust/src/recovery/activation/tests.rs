use std::{
    env, fs,
    future::ready,
    path::Path,
    process::Command,
    time::{Duration, Instant},
};

use argon2::{Argon2, PasswordHasher, password_hash::SaltString};

use crate::{
    bootstrap::storage::Database,
    queue::{
        AttemptOutcome, Claim, ClaimAudit, ClaimEvent, ClockReading, Lease, LeaseRequest, Queue,
        QueueError,
    },
};

use super::*;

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
        "INSERT INTO sites (id, name) VALUES (1, 'lab');
         INSERT INTO devices (id, ip, site_id, vendor, model, role, secret_id, secret_version)
             VALUES (1, '192.0.2.1', 1, 'tachyon', 'fixture', 'ap', 'radio', 1);",
    )
    .execute(&store.database)
    .await
    .unwrap();
    key
}

async fn insert_config_job(store: &SecretStore, request: &str, now: ClockReading) {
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
    tx.commit().await.unwrap();
}

async fn claim(queue: &Queue<FixtureAudit>, now: ClockReading) -> Lease {
    let request = LeaseRequest::new("worker", now, now.utc_ms + 60_000).unwrap();
    let Some(Claim::Ready(lease)) = queue.claim("1", &request, || now).await.unwrap() else {
        panic!("Expected a ready claim")
    };
    lease
}

async fn fail_job(store: &SecretStore, queue: &Queue<FixtureAudit>, now: ClockReading) {
    insert_config_job(store, "first", now).await;
    let lease = claim(queue, now).await;
    let _permit = queue.grant_permit(&lease, 1, || now).await.unwrap();
    queue
        .record_outcome(&lease, AttemptOutcome::Failed, || now)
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
    queue
        .enqueue("discarded", "1", failed_window.utc_ms)
        .await
        .unwrap();

    store.activate(11, 12, Some(key), &admin).await.unwrap();

    assert_eq!(queue.job_id("discarded").await.unwrap(), None);
    insert_config_job(&store, "after-restore", failed_window).await;
    for now in [failed_window, later_window] {
        let lease = claim(&queue, now).await;
        assert!(matches!(
            queue.grant_permit(&lease, 1, || now).await,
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

    insert_config_job(&store, "after-restore", failed_window).await;
    let lease = claim(&queue, failed_window).await;
    assert!(matches!(
        queue.grant_permit(&lease, 1, || failed_window).await,
        Err(QueueError::TransitionRejected)
    ));
    let lease = claim(&queue, later_window).await;
    assert!(queue.grant_permit(&lease, 1, || later_window).await.is_ok());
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
        store.export(11, admin.clone()).await.unwrap();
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
    }
}
