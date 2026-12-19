use std::{
    future::{Future, poll_fn},
    task::Poll,
};

use tokio::{net::TcpListener, sync::RwLock};

use crate::{
    admission::clock,
    auth::Admin,
    bootstrap::{
        HTTP_DRAIN_TIMEOUT, drain, inventory::Inventory, serve_until_shutdown, storage::MIGRATIONS,
    },
};

use super::*;

async fn fixture() -> (tempfile::TempDir, sqlx::SqlitePool, Backups) {
    let directory = tempfile::tempdir().unwrap();
    let pool = sqlx::SqlitePool::connect_with(
        sqlx::sqlite::SqliteConnectOptions::new()
            .filename(directory.path().join("manager.db"))
            .create_if_missing(true),
    )
    .await
    .unwrap();
    MIGRATIONS.run(&pool).await.unwrap();
    let root = directory.path();
    let store = SecretStore::open(pool.clone(), root.join("keys"), root.join("backups"))
        .await
        .unwrap();
    let recovery = store.setup(false).await.unwrap();
    store.verify(&recovery, &Admin::for_test()).await.unwrap();
    let version = store.stage_secret("test-radio", b"{}").await.unwrap();
    store.verify_secret("test-radio", version).await.unwrap();
    sqlx::query("INSERT INTO sites (id, name) VALUES (1, 'Backup test')")
        .execute(&pool)
        .await
        .unwrap();
    sqlx::query(
        "INSERT INTO devices (id, ip, site_id, vendor, model, role, secret_id,
                              secret_version, pinned_fingerprint, verified_serial)
         VALUES (1, '127.0.0.1', 1, 'tachyon', 'TNA-301', 'ap', 'test-radio', ?, zeroblob(32), 'test')",
    )
    .bind(version)
    .execute(&pool)
    .await
    .unwrap();
    let queue = Arc::new(Queue::new(pool.clone(), ClaimWriter, clock).await.unwrap());
    (
        directory,
        pool,
        Backups::new(store, queue, || clock().utc_ms),
    )
}

#[tokio::test]
async fn router_role_blocks_manual_and_scheduled_radio_backups() {
    let (_directory, pool, backups) = fixture().await;
    sqlx::query("UPDATE devices SET role = 'router', pin_approved_at = 0 WHERE id = 1")
        .execute(&pool)
        .await
        .unwrap();
    let ip = IpAddr::V4(std::net::Ipv4Addr::LOCALHOST);
    assert!(
        target(&mut pool.acquire().await.unwrap(), ip)
            .await
            .unwrap()
            .is_none()
    );
    assert_eq!(
        backups.due_backups(0, clock().utc_ms).await.unwrap(),
        Vec::<(i64, String)>::new()
    );
}

#[tokio::test]
async fn unresolved_password_rotation_blocks_manual_and_scheduled_backups() {
    let (_directory, pool, backups) = fixture().await;
    sqlx::query("UPDATE devices SET pin_approved_at = 0 WHERE id = 1")
        .execute(&pool)
        .await
        .unwrap();
    let new_version = backups
        .store
        .stage_secret("test-radio", b"{}")
        .await
        .unwrap();
    sqlx::query(
        "INSERT INTO password_rotations
            (device_id, secret_id, old_secret_version, new_secret_version, source, seed_id, slot,
             purpose, new_version, state, pinned_fingerprint, expected_model, expected_role,
             expected_serial, expected_firmware, restore_epoch, probe_budget, created_by)
         VALUES (1, 'test-radio', 1, ?, 'local', 'local-test', 'test', 'admin', 1,
                 'recovery_pending', zeroblob(32), 'TNA-301', 'ap', 'test', '1.12.3', 0, 0, 'test')",
    )
    .bind(new_version)
    .execute(&pool)
    .await
    .unwrap();
    let ip = IpAddr::V4(std::net::Ipv4Addr::LOCALHOST);
    let selected = || async {
        (
            target(&mut pool.acquire().await.unwrap(), ip)
                .await
                .unwrap()
                .is_some(),
            !backups
                .due_backups(0, clock().utc_ms)
                .await
                .unwrap()
                .is_empty(),
        )
    };
    assert_eq!(selected().await, (false, false));
    sqlx::query("UPDATE password_rotations SET state = 'cancelled', resolved_at = unixepoch()")
        .execute(&pool)
        .await
        .unwrap();
    assert_eq!(selected().await, (true, true));
}

#[tokio::test]
async fn registry_backup_support_selects_manual_and_scheduled_targets() {
    let (_directory, pool, backups) = fixture().await;
    let ip = IpAddr::V4(std::net::Ipv4Addr::LOCALHOST);
    for (vendor, model, role, selected) in [
        ("Tachyon", "tns-100", "switch", true),
        ("tachyon", "TNA-301", "ap", true),
        ("tachyon", "TNS-100", "ap", false),
        ("tachyon", "TNA-301", "switch", false),
        ("mikrotik", "E60iUGS", "router", false),
        ("tachyon", "TNA-999", "ap", false),
    ] {
        sqlx::query(
            "UPDATE devices SET vendor = ?, model = ?, role = ?, pin_approved_at = 0 WHERE id = 1",
        )
        .bind(vendor)
        .bind(model)
        .bind(role)
        .execute(&pool)
        .await
        .unwrap();
        let manual = target(&mut pool.acquire().await.unwrap(), ip)
            .await
            .unwrap()
            .is_some();
        let scheduled = !backups
            .due_backups(0, clock().utc_ms)
            .await
            .unwrap()
            .is_empty();
        assert_eq!(
            (manual, scheduled),
            (selected, selected),
            "{vendor} {model} {role}"
        );
    }
}

#[tokio::test]
async fn shutdown_refuses_a_backup_waiting_for_the_claim_transaction() {
    let (_directory, pool, backups) = fixture().await;
    let writer = pool.begin_with("BEGIN IMMEDIATE").await.unwrap();
    let now = clock();
    let request = LeaseRequest::new("backup-test", now, now.utc_ms + 10_000).unwrap();
    let key = "backup:1:1:shutdown";
    let mut claim = std::pin::pin!(backups.claim(1, "1", key, &request));
    poll_fn(|cx| {
        assert!(claim.as_mut().poll(cx).is_pending());
        Poll::Ready(())
    })
    .await;

    backups.stop_admission(Instant::now());
    assert!(matches!(claim.await, Err(Error::Busy)));
    writer.rollback().await.unwrap();

    assert_eq!(backups.status(key).await.unwrap(), BackupStatus::Missing);
    backups.drain().await;
}

#[tokio::test]
async fn shutdown_releases_backup_gate_when_result_storage_stalls() {
    let (_directory, pool, backups) = fixture().await;
    let now = clock();
    let request = LeaseRequest::new("backup-test", now, now.utc_ms + LEASE_MS).unwrap();
    let key = "backup:1:1:storage-stall";
    let lease = backups.claim(1, "1", key, &request).await.unwrap().unwrap();
    let ip = IpAddr::V4(std::net::Ipv4Addr::LOCALHOST);
    let device = target(&mut pool.acquire().await.unwrap(), ip)
        .await
        .unwrap()
        .unwrap();
    let write = backups.store.writes.lock().await;
    let gate = Arc::new(RwLock::new(()));
    let permit = Arc::new(Arc::clone(&gate).read_owned().await);
    let inventory = Inventory::new(backups.store.clone(), watch::channel(()).0);
    let (storage_waiting, storage_wait) = tokio::sync::oneshot::channel();
    let worker = backups.clone();
    backups.tasks.lock().await.spawn(async move {
        let _permit = permit;
        let actor = "test-operator";
        let mut complete =
            std::pin::pin!(worker.complete(&lease, ip, &device, actor, key, Ok(sample_export()),));
        poll_fn(|cx| {
            assert!(complete.as_mut().poll(cx).is_pending());
            Poll::Ready(())
        })
        .await;
        storage_waiting.send(()).unwrap();
        assert!(!complete.await.unwrap());
    });

    let stopped_at = std::cell::OnceCell::new();
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    serve_until_shutdown(
        listener,
        axum::Router::new(),
        async {
            storage_wait.await.unwrap();
            let now = Instant::now();
            stopped_at.set(now).unwrap();
            backups.stop_admission(now);
        },
        drain(&pool, &pool, &inventory, &backups, &gate),
        HTTP_DRAIN_TIMEOUT,
    )
    .await
    .unwrap();
    let elapsed = stopped_at.get().unwrap().elapsed();
    assert!(
        (DRAIN_BUDGET..DRAIN_BUDGET + Duration::from_secs(1)).contains(&elapsed),
        "Shutdown took {elapsed:?} while backup storage was blocked."
    );
    assert!(pool.is_closed());
    drop(write);

    let readback = sqlx::SqlitePool::connect_with((*pool.connect_options()).clone())
        .await
        .unwrap();
    let result: Option<String> = sqlx::query_scalar(
        "SELECT result FROM queue_backup_jobs JOIN queue_jobs ON job_id = queue_jobs.id
         WHERE operation_key = ?",
    )
    .bind(key)
    .fetch_one(&readback)
    .await
    .unwrap();
    assert_eq!(result, None);
}

fn sample_export() -> Map<String, Value> {
    let mut export: Map<String, Value> = serde_json::from_str(include_str!(
        "../../../../tests/fixtures/tachyon/management_zone_dhcp.json"
    ))
    .unwrap();
    export.insert("system".into(), json!({"users": [{"username": "admin"}]}));
    export.insert("services".into(), json!({"snmp": {"enabled": false}}));
    export
}

#[tokio::test]
async fn backup_audit_failure_rolls_back_snapshot_result_and_site_release() {
    let (_directory, pool, backups) = fixture().await;
    let now = clock();
    let request = LeaseRequest::new("backup-test", now, now.utc_ms + 10_000).unwrap();
    let key = "backup:1:1:test";
    let lease = backups
        .queue
        .claim_backup(1, "1", key, &request, clock)
        .await
        .unwrap()
        .unwrap();
    let ip = IpAddr::V4(std::net::Ipv4Addr::LOCALHOST);
    let device = target(&mut pool.acquire().await.unwrap(), ip)
        .await
        .unwrap()
        .unwrap();
    let export = sample_export();
    let actor = "test-operator";
    sqlx::query(
        "CREATE TRIGGER reject_backup_audit BEFORE INSERT ON audit_events
         WHEN NEW.action = 'backup.saved' BEGIN SELECT RAISE(ABORT, 'test'); END",
    )
    .execute(&pool)
    .await
    .unwrap();

    assert!(matches!(
        backups
            .finish(&lease, ip, &device, actor, key, Ok(export.clone()))
            .await,
        Err(Error::Database(_))
    ));
    assert_eq!(backups.status(key).await.unwrap(), BackupStatus::Pending);
    let count = sqlx::query_scalar::<_, i64>("SELECT COUNT(*) FROM config_snapshots")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(count, 0);

    sqlx::query("DROP TRIGGER reject_backup_audit")
        .execute(&pool)
        .await
        .unwrap();
    backups
        .finish(&lease, ip, &device, actor, key, Ok(export))
        .await
        .unwrap();
    let BackupStatus::Finished(result) = backups.status(key).await.unwrap() else {
        panic!("backup result did not commit");
    };
    let BackupOutcome::Saved(decision) = serde_json::from_str(&result).unwrap() else {
        panic!("backup did not save a snapshot");
    };
    let ip = ip.to_string();
    let snapshot = backups
        .store
        .config_snapshot(&ip, None)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        serde_json::to_value(snapshot).unwrap()["config_hash"],
        decision.config_hash
    );
}

#[tokio::test]
async fn pruning_keeps_attempt_snapshot_links() {
    let (_directory, pool, _) = fixture().await;
    let mut tx = pool.begin_with("BEGIN IMMEDIATE").await.unwrap();
    sqlx::raw_sql(
        "WITH RECURSIVE ids(id) AS (VALUES(1) UNION ALL SELECT id + 1 FROM ids WHERE id < 53)
         INSERT INTO config_snapshots
             (id, device_id, captured_at, schema_version, config_hash, generation, ciphertext)
         SELECT id, 1, 0, 1, hex(zeroblob(32)), 1, 'fixture' FROM ids;
         INSERT INTO audit_events (id, actor, request_id, action)
         VALUES (100, 'operator', 'before', 'write');
         INSERT INTO queue_jobs VALUES (1, 'config:fixture', '1', 'dispatching', 0, 0);
         INSERT INTO config_job_admission
             (job_id, actor_id, actor, request_id, intent_digest, intent_json, target_ids)
         VALUES (1, 1, 'operator', 'before', X'01', '{}', '[1]');
         INSERT INTO config_write_attempts (id, job_id, target_id, ap_id, intent_digest, started_at)
         VALUES (100, 1, 1, 1, X'01', 0);",
    )
    .execute(&mut *tx)
    .await
    .unwrap();

    let link_columns: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM pragma_table_info('config_write_attempts') WHERE name = 'pre_push_id'",
    )
    .fetch_one(&mut *tx)
    .await
    .unwrap();
    if link_columns == 0 {
        crate::snapshots::retention::prune(&mut tx, 1)
            .await
            .unwrap();
        let count: i64 = sqlx::query_scalar("SELECT count(*) FROM config_snapshots")
            .fetch_one(&mut *tx)
            .await
            .unwrap();
        assert_eq!(count, 53);
        sqlx::raw_sql(
            "ALTER TABLE config_write_attempts ADD COLUMN pre_push_id
                 INTEGER REFERENCES config_snapshots(id) ON DELETE SET NULL;
             ALTER TABLE config_write_attempts ADD COLUMN post_push_id
                 INTEGER REFERENCES config_snapshots(id) ON DELETE SET NULL;",
        )
        .execute(&mut *tx)
        .await
        .unwrap();
    }
    sqlx::query("UPDATE config_write_attempts SET pre_push_id = 1, post_push_id = 2")
        .execute(&mut *tx)
        .await
        .unwrap();

    crate::snapshots::retention::prune(&mut tx, 1)
        .await
        .unwrap();
    let ids: Vec<i64> = sqlx::query_scalar("SELECT id FROM config_snapshots ORDER BY id")
        .fetch_all(&mut *tx)
        .await
        .unwrap();
    assert_eq!(ids, (1..=53).filter(|id| *id != 3).collect::<Vec<_>>());
}

#[tokio::test]
async fn manual_completion_after_scan_prevents_scheduled_export() {
    let (_directory, pool, backups) = fixture().await;
    sqlx::query("UPDATE devices SET pin_approved_at = 0 WHERE id = 1")
        .execute(&pool)
        .await
        .unwrap();
    let now = backups.clock().utc_ms;
    let due = backups.due_backups(0, now).await.unwrap();
    assert_eq!(due, [(1, "127.0.0.1".into())]);

    let reading = backups.clock();
    let request = LeaseRequest::new("manual-test", reading, reading.utc_ms + LEASE_MS).unwrap();
    let manual = "backup:1:1:manual";
    let lease = backups
        .claim(1, "1", manual, &request)
        .await
        .unwrap()
        .unwrap();
    let ip = "127.0.0.1".parse().unwrap();
    let device = target(&mut pool.acquire().await.unwrap(), ip)
        .await
        .unwrap()
        .unwrap();
    backups
        .finish(&lease, ip, &device, "operator", manual, Ok(sample_export()))
        .await
        .unwrap();
    backups.queue.forget_backup(&lease).await;

    let (id, ip) = &due[0];
    let permit = Arc::new(Arc::new(RwLock::new(())).read_owned().await);
    assert!(matches!(
        backups.start_scheduled(*id, ip, now, permit).await,
        Err(Error::Busy)
    ));
    assert!(backups.tasks.lock().await.is_empty());
}

#[tokio::test]
async fn first_verified_discovery_is_due_for_immediate_backup_once() {
    let (_directory, pool, backups) = fixture().await;
    let now = backups.clock().utc_ms;
    sqlx::query("UPDATE devices SET pin_approved_at = ? WHERE id = 1")
        .bind(now.div_euclid(1_000))
        .execute(&pool)
        .await
        .unwrap();
    // A verified device in a named site (not "Unassigned") keeps the
    // 1-hour initial delay and is not due immediately.
    sqlx::query("UPDATE sites SET name = 'Lab' WHERE id = 1")
        .execute(&pool)
        .await
        .unwrap();
    let due = backups.due_backups(0, now).await.unwrap();
    assert!(
        due.is_empty(),
        "named-site device must wait for the initial delay: {due:?}"
    );
    // A newly onboarded device still in "Unassigned" is due immediately
    // so the first backup can sync its SNMP location and site.
    sqlx::query("INSERT INTO sites (id, name) VALUES (2, 'Unassigned')")
        .execute(&pool)
        .await
        .unwrap();
    sqlx::query("UPDATE devices SET site_id = 2 WHERE id = 1")
        .execute(&pool)
        .await
        .unwrap();
    let due = backups.due_backups(0, now).await.unwrap();
    assert_eq!(due, [(1, "127.0.0.1".into())]);

    sqlx::query(
        "INSERT INTO config_snapshots (device_id, captured_at, schema_version, config_hash, generation, ciphertext)
         VALUES (1, ?, 1, ?, 1, '')",
    )
    .bind(now)
    .bind("0".repeat(64))
    .execute(&pool)
    .await
    .unwrap();
    let due = backups.due_backups(0, now).await.unwrap();
    assert!(due.is_empty(), "snapshot exists: no immediate re-backup");
}

#[tokio::test]
async fn failed_first_backup_attempt_is_not_immediately_reselected() {
    use crate::queue::backup::DAILY_INTERVAL_MS;

    let (_directory, pool, backups) = fixture().await;
    let now = backups.clock().utc_ms;
    sqlx::query("UPDATE devices SET pin_approved_at = ? WHERE id = 1")
        .bind(now.div_euclid(1_000))
        .execute(&pool)
        .await
        .unwrap();
    sqlx::query("INSERT INTO sites (id, name) VALUES (2, 'Unassigned')")
        .execute(&pool)
        .await
        .unwrap();
    sqlx::query("UPDATE devices SET site_id = 2 WHERE id = 1")
        .execute(&pool)
        .await
        .unwrap();
    assert_eq!(
        sqlx::query_scalar::<_, i64>("SELECT COUNT(*) FROM config_snapshots")
            .fetch_one(&pool)
            .await
            .unwrap(),
        0
    );
    let due = backups.due_backups(0, now).await.unwrap();
    assert_eq!(due, [(1, "127.0.0.1".into())]);

    let reading = backups.clock();
    let request =
        LeaseRequest::new("first-backup-test", reading, reading.utc_ms + LEASE_MS).unwrap();
    let day = now.div_euclid(DAILY_INTERVAL_MS);
    let key = format!("backup:1:0:daily-{day}");
    let lease = backups
        .claim(1, "2", &key, &request)
        .await
        .unwrap()
        .unwrap();
    let ip = "127.0.0.1".parse().unwrap();
    let device = target(&mut pool.acquire().await.unwrap(), ip)
        .await
        .unwrap()
        .unwrap();
    backups
        .finish(
            &lease,
            ip,
            &device,
            "system:backup-scheduler",
            &key,
            Err(BackupFailure::ReadFailed),
        )
        .await
        .unwrap();
    backups.queue.forget_backup(&lease).await;

    assert_eq!(
        sqlx::query_scalar::<_, i64>("SELECT COUNT(*) FROM config_snapshots")
            .fetch_one(&pool)
            .await
            .unwrap(),
        0
    );
    let due = backups.due_backups(0, now + 1_000).await.unwrap();
    assert!(
        due.is_empty(),
        "failed recorded attempt must hold the daily cooldown: {due:?}"
    );
}

mod alerts;

#[tokio::test]
async fn scheduled_failure_after_midnight_scan_prevents_another_export() {
    use std::sync::atomic::{AtomicI64, Ordering};

    use crate::queue::backup::DAILY_INTERVAL_MS;

    let (_directory, pool, mut backups) = fixture().await;
    sqlx::query("UPDATE devices SET pin_approved_at = 0 WHERE id = 1")
        .execute(&pool)
        .await
        .unwrap();
    let day = 20_800;
    let midnight = day * DAILY_INTERVAL_MS;
    let utc_ms = Arc::new(AtomicI64::new(midnight - 1_000));
    let backup_clock = Arc::clone(&utc_ms);
    backups.utc_ms = Arc::new(move || backup_clock.load(Ordering::Relaxed));

    let yesterday_key = format!("backup:1:0:daily-{}", day - 1);
    let reading = backups.clock();
    let request = LeaseRequest::new("scheduled-test", reading, reading.utc_ms + LEASE_MS).unwrap();
    let lease = backups
        .claim(1, "1", &yesterday_key, &request)
        .await
        .unwrap()
        .unwrap();

    utc_ms.store(midnight, Ordering::Relaxed);
    let due = backups.due_backups(0, midnight).await.unwrap();
    assert_eq!(due, [(1, "127.0.0.1".into())]);

    utc_ms.store(midnight + 1_000, Ordering::Relaxed);
    let ip = "127.0.0.1".parse().unwrap();
    let device = target(&mut pool.acquire().await.unwrap(), ip)
        .await
        .unwrap()
        .unwrap();
    backups
        .finish(
            &lease,
            ip,
            &device,
            "system:backup-scheduler",
            &yesterday_key,
            Err(BackupFailure::ReadFailed),
        )
        .await
        .unwrap();
    backups.queue.forget_backup(&lease).await;

    let (id, ip) = &due[0];
    let permit = Arc::new(Arc::new(RwLock::new(())).read_owned().await);
    assert!(matches!(
        backups.start_scheduled(*id, ip, midnight, permit).await,
        Err(Error::Busy)
    ));
    assert!(backups.tasks.lock().await.is_empty());
}

#[tokio::test]
async fn result_expiring_between_claim_and_prune_survives_a_backward_clock_step() {
    use crate::queue::backup::DAILY_INTERVAL_MS;

    let (_directory, pool, backups) = fixture().await;
    let at = |utc_ms| ClockReading {
        utc_ms,
        monotonic: MonotonicInstant::now(),
    };
    let saved_at = clock().utc_ms;
    let original = "backup:1:1:original";
    let request = LeaseRequest::new("original-test", at(saved_at), saved_at + LEASE_MS).unwrap();
    let lease = backups
        .queue
        .claim_backup(1, "1", original, &request, || at(saved_at))
        .await
        .unwrap()
        .unwrap();
    let mut tx = pool.begin_with("BEGIN IMMEDIATE").await.unwrap();
    let decision = backups
        .store
        .save_config_snapshot(&mut tx, 1, saved_at, sample_export())
        .await
        .unwrap();
    let original_id = decision.id;
    let outcome = BackupOutcome::Saved(decision);
    let expected = BackupStatus::Finished(serde_json::to_string(&outcome).unwrap());
    backups
        .queue
        .finish_backup(&mut tx, &lease, &outcome, at(saved_at))
        .await
        .unwrap();
    tx.commit().await.unwrap();
    backups.queue.forget_backup(&lease).await;

    let expires = saved_at + DAILY_INTERVAL_MS;
    let created = expires - 1;
    let mut tx = pool.begin_with("BEGIN IMMEDIATE").await.unwrap();
    let mut export = sample_export();
    for version in 1..50 {
        export["system"]["name"] = json!(format!("version-{version}"));
        backups
            .store
            .save_config_snapshot(&mut tx, 1, created, export.clone())
            .await
            .unwrap();
    }
    tx.commit().await.unwrap();

    let request = LeaseRequest::new("new-test", at(created), created + LEASE_MS).unwrap();
    let lease = backups
        .queue
        .claim_backup(1, "1", "backup:1:1:new", &request, || at(created))
        .await
        .unwrap()
        .unwrap();
    let mut tx = pool.begin_with("BEGIN IMMEDIATE").await.unwrap();
    export["system"]["name"] = json!("newest");
    let decision = backups
        .store
        .save_config_snapshot(&mut tx, 1, expires, export)
        .await
        .unwrap();
    backups
        .queue
        .finish_backup(
            &mut tx,
            &lease,
            &BackupOutcome::Saved(decision),
            at(expires),
        )
        .await
        .unwrap();
    tx.commit().await.unwrap();
    backups.queue.forget_backup(&lease).await;

    assert_eq!(
        backups
            .queue
            .backup_status(original, || at(expires))
            .await
            .unwrap(),
        BackupStatus::Missing
    );
    assert_eq!(
        backups
            .queue
            .backup_status(original, || at(created))
            .await
            .unwrap(),
        expected
    );
    assert!(
        backups
            .store
            .config_snapshot("127.0.0.1", Some(original_id))
            .await
            .unwrap()
            .is_some()
    );
}

#[cfg(feature = "bench")]
mod hex;
