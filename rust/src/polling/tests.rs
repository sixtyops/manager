use std::{
    cell::Cell,
    future::pending,
    sync::atomic::{AtomicUsize, Ordering},
};

use sqlx::SqlitePool;
use tokio::{sync::oneshot, time::timeout};

use super::*;
use crate::{
    admission::Service, bootstrap::storage::Database, queue::ClockReading, recovery::SecretStore,
};

async fn exhaust(pool: &SqlitePool) -> Vec<sqlx::pool::PoolConnection<sqlx::Sqlite>> {
    let mut held = Vec::new();
    for _ in 0..pool.options().get_max_connections() {
        held.push(pool.acquire().await.unwrap());
    }
    held
}

#[tokio::test]
async fn shutdown_cancels_scan_and_prune_pool_waits() {
    let root = tempfile::tempdir().unwrap();
    let database = Database::open(&root.path().join("data/manager.sqlite"))
        .await
        .unwrap();
    let store = SecretStore::open(
        database.pool().clone(),
        root.path().join("keys"),
        root.path().join("backups"),
    )
    .await
    .unwrap();
    let service = Service::open(database.pool()).await.unwrap();
    let inventory = Inventory::new(store, service.job_revision.clone());

    for blocked in [database.pool(), service.pool()] {
        let held = exhaust(blocked).await;
        let (stop, receiver) = watch::channel(false);
        let worker = run(
            service.queue().clone(),
            inventory.clone(),
            Arc::new(RwLock::new(())),
            receiver,
        );
        tokio::pin!(worker);
        assert!(
            timeout(Duration::from_millis(50), &mut worker)
                .await
                .is_err()
        );
        stop.send_replace(true);
        timeout(Duration::from_millis(250), &mut worker)
            .await
            .unwrap();
        drop(held);
    }
}

#[tokio::test]
async fn drain_aborts_a_task_that_cannot_finish() {
    let mut tasks = JoinSet::new();
    let (sender, receiver) = oneshot::channel::<()>();
    tasks.spawn(async move {
        let _sender = sender;
        pending::<()>().await;
    });
    timeout(
        Duration::from_millis(250),
        drain(tasks, Instant::now() + Duration::from_millis(25)),
    )
    .await
    .unwrap();
    assert!(
        timeout(Duration::from_millis(250), receiver)
            .await
            .unwrap()
            .is_err()
    );
}

#[tokio::test]
async fn read_uses_the_remaining_lease_and_skips_io_after_expiry() {
    let (_root, _database, service, _inventory) = poll_fixture("TNA-303X").await;

    let start = clock();
    let elapsed = Duration::from_millis(19_950);
    let after_claim = Instant::now();
    let request = LeaseRequest::new(
        "test-poll",
        ClockReading {
            monotonic: after_claim.into_std().checked_sub(elapsed).unwrap(),
            ..start
        },
        start.utc_ms + POLL_LEASE_MILLIS,
    )
    .unwrap();
    let lease = service
        .queue()
        .claim_poll(1, 0, "1", &request, || ClockReading {
            monotonic: after_claim.into_std(),
            utc_ms: start.utc_ms + 19_950,
        })
        .await
        .unwrap()
        .unwrap();

    let deadline = read_deadline(&lease, after_claim);
    assert_eq!(deadline - after_claim, Duration::from_millis(50));
    assert!(matches!(
        timeout_at_read(deadline, pending::<()>()).await,
        Err(ReadError::Deadline)
    ));

    let io_started = Cell::new(false);
    let result = timeout_at_read(deadline, async { io_started.set(true) }).await;
    assert!(matches!(result, Err(ReadError::Deadline)));
    assert!(!io_started.get());
}

#[tokio::test]
async fn read_gets_full_budget_when_claim_is_new() {
    let (_root, _database, service, _inventory) = poll_fixture("TNA-303X").await;
    let start = clock();
    let after_claim = Instant::now();
    let request = LeaseRequest::new("test-poll", start, start.utc_ms + POLL_LEASE_MILLIS).unwrap();
    let lease = service
        .queue()
        .claim_poll(1, 0, "1", &request, || ClockReading {
            monotonic: after_claim.into_std(),
            utc_ms: start.utc_ms,
        })
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        read_deadline(&lease, after_claim) - after_claim,
        READ_BUDGET
    );
}

async fn poll_fixture(model: &str) -> (tempfile::TempDir, Database, Service, Inventory) {
    let root = tempfile::tempdir().unwrap();
    let database = Database::open(&root.path().join("data/manager.sqlite"))
        .await
        .unwrap();
    let store = SecretStore::open(
        database.pool().clone(),
        root.path().join("keys"),
        root.path().join("backups"),
    )
    .await
    .unwrap();
    let service = Service::open(database.pool()).await.unwrap();
    let inventory = Inventory::new(store, service.job_revision.clone());
    sqlx::raw_sql(
        "INSERT INTO sites (id, name) VALUES (1, 'Test site');
         INSERT INTO secret_versions (secret_id, version, state, generation, ciphertext)
             VALUES ('test-ap', 1, 'pending', 1, 'test');",
    )
    .execute(database.pool())
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO devices (id, ip, site_id, vendor, model, role, secret_id, secret_version)
         VALUES (1, 'invalid address', 1, 'Tachyon', ?, 'ap', 'test-ap', 1)",
    )
    .bind(model)
    .execute(database.pool())
    .await
    .unwrap();
    (root, database, service, inventory)
}

#[tokio::test]
async fn poller_concurrency_uses_default_and_stored_value() {
    let (_root, database, _service, inventory) = poll_fixture("TNA-303X").await;
    assert_eq!(inventory.poller_concurrency().await.unwrap(), 48);
    sqlx::query("UPDATE settings SET value = '129' WHERE key = 'poller_concurrency'")
        .execute(database.pool())
        .await
        .unwrap();
    assert_eq!(inventory.poller_concurrency().await.unwrap(), 48);
    sqlx::query("INSERT INTO settings (key, value) VALUES ('poller_concurrency', '64')")
        .execute(database.pool())
        .await
        .unwrap();
    assert_eq!(inventory.poller_concurrency().await.unwrap(), 64);
    sqlx::query("UPDATE settings SET value = '129' WHERE key = 'poller_concurrency'")
        .execute(database.pool())
        .await
        .unwrap();
    assert_eq!(inventory.poller_concurrency().await.unwrap(), 48);
    sqlx::query("UPDATE settings SET value = 'bad' WHERE key = 'poller_concurrency'")
        .execute(database.pool())
        .await
        .unwrap();
    assert_eq!(inventory.poller_concurrency().await.unwrap(), 48);
}

#[tokio::test]
async fn live_poller_never_exceeds_default_or_stored_slots() {
    for (configured, slots, slot_count) in [(None, 48, 48_i64), (Some("4"), 4, 4_i64)] {
        let (_root, database, service, inventory) = poll_fixture("TNA-303X").await;
        if let Some(value) = configured {
            sqlx::query("INSERT INTO settings (key, value) VALUES ('poller_concurrency', ?)")
                .bind(value)
                .execute(database.pool())
                .await
                .unwrap();
        }
        for id in 2..=(slot_count + 8) {
            let secret_id = format!("test-ap-{id}");
            sqlx::query("INSERT INTO secret_versions (secret_id, version, state, generation, ciphertext) VALUES (?, 1, 'pending', 1, 'test')")
                .bind(&secret_id).execute(database.pool()).await.unwrap();
            let ip = format!("invalid address {id}");
            sqlx::query("INSERT INTO devices (id, ip, site_id, vendor, model, role, secret_id, secret_version) VALUES (?, ?, 1, 'Tachyon', 'TNA-303X', 'ap', ?, 1)")
                .bind(id).bind(ip).bind(secret_id).execute(database.pool()).await.unwrap();
        }
        let current = Arc::new(AtomicUsize::new(0));
        let peak = Arc::new(AtomicUsize::new(0));
        let (stop, receiver) = watch::channel(false);
        let fake_current = current.clone();
        let fake_peak = peak.clone();
        let fake: PollFn = Arc::new(move |_, _, _, _, _, _| {
            let current = fake_current.clone();
            let peak = fake_peak.clone();
            Box::pin(async move {
                let count = current.fetch_add(1, Ordering::SeqCst) + 1;
                peak.fetch_max(count, Ordering::SeqCst);
                tokio::time::sleep(Duration::from_millis(30)).await;
                current.fetch_sub(1, Ordering::SeqCst);
                Ok(PollOutcome::Unverified)
            })
        });
        let worker = run_with_poll(
            service.queue().clone(),
            inventory,
            Arc::new(RwLock::new(())),
            receiver,
            fake,
        );
        tokio::pin!(worker);
        timeout(Duration::from_millis(350), &mut worker).await.ok();
        stop.send_replace(true);
        timeout(Duration::from_secs(3), &mut worker).await.unwrap();
        assert!(peak.load(Ordering::SeqCst) <= slots);
    }
}

#[test]
fn reserve_polls_uses_configured_concurrency() {
    let due = (1..=64).map(|id| (id, 0, id, id <= 20)).collect();
    let mut cursor = 0;
    let reserved = reserve_polls(due, &HashMap::new(), &VecDeque::new(), &mut cursor, 48);
    assert_eq!(reserved.len(), 48);
    assert_eq!(reserved.iter().filter(|poll| poll.3).count(), 16);
    assert_eq!(reserved.iter().filter(|poll| !poll.3).count(), 32);
    assert_eq!(reserved.first().map(|poll| poll.2), Some(1));
    assert_eq!(reserved.last().map(|poll| poll.2), Some(52));
}

#[test]
fn reserve_polls_keeps_health_capacity_at_minimum_concurrency() {
    for (slots, expected_first, expected_health) in
        [(4, 3_i64, 1_usize), (5, 4, 1), (16, 15, 1), (17, 16, 1)]
    {
        let due = (1_i64..=17)
            .take(slots)
            .map(|id| (id, 0, id, id <= expected_first))
            .collect();
        let mut cursor = 0;
        let reserved = reserve_polls(due, &HashMap::new(), &VecDeque::new(), &mut cursor, slots);
        assert_eq!(reserved.len(), slots);
        assert_eq!(
            reserved.iter().filter(|poll| poll.3).count(),
            slots - expected_health
        );
        assert_eq!(
            reserved.iter().filter(|poll| !poll.3).count(),
            expected_health
        );
    }
}

#[test]
fn reserve_polls_never_borrows_first_contact_slots_for_health() {
    let due = (1..=48).map(|id| (id, 0, id, false)).collect();
    let mut cursor = 0;
    let reserved = reserve_polls(due, &HashMap::new(), &VecDeque::new(), &mut cursor, 48);
    assert_eq!(reserved.len(), 32);
    assert!(reserved.iter().all(|poll| !poll.3));
}

#[tokio::test]
async fn failed_claim_readback_keeps_the_device_fenced_and_releases_restore() {
    let (_root, database, service, inventory) = poll_fixture("TNA-303X").await;
    reject_poll_commits(&database).await;

    let held = exhaust(service.pool()).await;
    let gate = RwLock::new(());
    let (_stop, mut receiver) = watch::channel(false);
    let attempt = poll_device(
        service.queue(),
        &inventory,
        &gate,
        &mut receiver,
        (1, 0, 1),
        PollKind::Health,
    );
    tokio::pin!(attempt);
    assert!(
        timeout(Duration::from_millis(25), &mut attempt)
            .await
            .is_err()
    );

    let restore = gate.write();
    tokio::pin!(restore);
    assert!(
        timeout(Duration::from_millis(25), &mut restore)
            .await
            .is_err()
    );
    drop(held);
    let PollOutcome::Readback(readback) = timeout(Duration::from_secs(1), &mut attempt)
        .await
        .unwrap()
        .unwrap()
    else {
        panic!("expected an uncertain claim");
    };

    service.pool().close().await;
    let _restore_permit = timeout(Duration::from_secs(1), &mut restore).await.unwrap();
    let mut pending = VecDeque::from([PendingPoll {
        device: ActivePoll {
            id: 1,
            site: 1,
            kind: PollKind::Health,
        },
        readback,
    }]);
    for _ in 0..2 {
        reconcile_next(service.queue(), &inventory, &mut pending).await;
        assert_eq!(pending.front().map(|poll| poll.device.id), Some(1));
    }
}

#[tokio::test]
async fn unsupported_model_is_excluded_from_scan_claim_and_reader_input() {
    let (_root, database, service, inventory) = poll_fixture("TNA-399").await;
    assert_eq!(inventory.due_polls(0).await.unwrap(), []);
    assert!(inventory.poll_device(1, 0).await.unwrap().is_none());

    let (_stop, mut receiver) = watch::channel(false);
    assert!(matches!(
        poll_device(
            service.queue(),
            &inventory,
            &RwLock::new(()),
            &mut receiver,
            (1, 0, 1),
            PollKind::FirstContact
        )
        .await
        .unwrap(),
        PollOutcome::Unverified,
    ));
    assert_eq!(inventory.pollable_target_count().await.unwrap(), 0);
    let jobs: i64 = sqlx::query_scalar("SELECT count(*) FROM queue_poll_jobs")
        .fetch_one(database.pool())
        .await
        .unwrap();
    assert_eq!(jobs, 0);
}

async fn reject_poll_commits(database: &Database) {
    sqlx::raw_sql(
        "CREATE TABLE commit_check (
             site_id INTEGER REFERENCES sites(id) DEFERRABLE INITIALLY DEFERRED
         );
         CREATE TRIGGER reject_poll_claim AFTER INSERT ON queue_poll_jobs
         BEGIN INSERT INTO commit_check VALUES (-1); END;",
    )
    .execute(database.pool())
    .await
    .unwrap();
}

#[tokio::test]
async fn unresolved_claims_reserve_poll_slots_and_fence_deleted_devices() {
    let (_root, database, service, inventory) = poll_fixture("TNA-303X").await;
    reject_poll_commits(&database).await;
    let queue = service.queue();
    let gate = RwLock::new(());
    let (_stop, mut receiver) = watch::channel(false);
    let active = HashMap::new();
    let mut pending = VecDeque::new();

    let extra = i64::try_from(MAX_POLL_SLOTS).unwrap() + 1;
    for id in 2..=extra {
        let secret = format!("test-ap-{id}");
        sqlx::query(
            "INSERT INTO secret_versions (secret_id, version, state, generation, ciphertext)
             VALUES (?, 1, 'pending', 1, 'test')",
        )
        .bind(&secret)
        .execute(database.pool())
        .await
        .unwrap();
        sqlx::query(
            "INSERT INTO devices (id, ip, site_id, vendor, model, role, secret_id, secret_version)
             VALUES (?, ?, 1, 'Tachyon', 'TNA-303X', 'ap', ?, 1)",
        )
        .bind(id)
        .bind(format!("invalid address {id}"))
        .bind(secret)
        .execute(database.pool())
        .await
        .unwrap();
    }
    let due = inventory.due_polls(0).await.unwrap();
    let PollOutcome::Readback(readback) = poll_device(
        queue,
        &inventory,
        &gate,
        &mut receiver,
        (1, 0, 1),
        PollKind::FirstContact,
    )
    .await
    .unwrap() else {
        panic!("expected an uncertain claim");
    };
    assert!(matches!(readback, PollReadback::Claim { .. }));
    pending.push_back(PendingPoll {
        device: ActivePoll {
            id: 1,
            site: 1,
            kind: PollKind::FirstContact,
        },
        readback,
    });
    let mut cursor = 0;
    let other_sites = (2..=5).map(|id| (id, 0, id, true)).collect();
    let reserved = reserve_polls(other_sites, &active, &pending, &mut cursor, MAX_POLL_SLOTS);
    assert_eq!(reserved.len(), MAX_POLL_SLOTS - 1);
    assert_eq!(reserved.first().map(|poll| poll.0), Some(2));

    sqlx::query("DELETE FROM devices WHERE id = 1")
        .execute(database.pool())
        .await
        .unwrap();
    let held = exhaust(service.pool()).await;
    for _ in 0..MAX_POLL_SLOTS {
        reconcile_next(queue, &inventory, &mut pending).await;
        assert_eq!(
            reserve_polls(due.clone(), &active, &pending, &mut cursor, MAX_POLL_SLOTS),
            []
        );
    }
    assert_eq!(pending.len(), 1);
    assert_eq!(pending.front().map(|poll| poll.device.id), Some(1));

    drop(held);
    reconcile_next(queue, &inventory, &mut pending).await;
    assert_eq!(pending.len(), 0);
    let due = inventory.due_polls(0).await.unwrap();
    assert_eq!(
        reserve_polls(due, &active, &pending, &mut cursor, MAX_POLL_SLOTS),
        [(2, 0, 1, true)]
    );
}

#[test]
fn stale_alert_respects_the_threshold_rate_limit_and_recovery() {
    let mut now = Instant::now();
    let mut staleness = PollStaleness::default();

    assert!(!staleness.report(now, 3));
    now += STALE_AFTER.checked_sub(Duration::from_secs(1)).unwrap();
    assert!(!staleness.report(now, 3));
    now += Duration::from_secs(1);
    assert!(staleness.report(now, 3));
    assert!(!staleness.report(now, 3));

    now += STALE_REPEAT.checked_sub(Duration::from_secs(1)).unwrap();
    assert!(!staleness.report(now, 3));
    now += Duration::from_secs(1);
    assert!(staleness.report(now, 3));

    staleness.succeeded(now);
    assert_eq!(staleness.last_alert, None);
    now += STALE_REPEAT;
    assert!(!staleness.report(now, 3));
    now += STALE_AFTER.checked_sub(STALE_REPEAT).unwrap();
    assert!(staleness.report(now, 3));
}

#[test]
fn first_pollable_target_gets_six_hours_after_an_empty_period() {
    let mut now = Instant::now();
    let mut staleness = PollStaleness::default();
    assert!(!staleness.report(now, 0));

    for _ in 0..2 {
        now += Duration::from_hours(7);
        assert!(!staleness.report(now, 0));
        assert!(!staleness.report(now, 1));
        now += STALE_AFTER.checked_sub(Duration::from_secs(1)).unwrap();
        assert!(!staleness.report(now, 1));
        now += Duration::from_secs(1);
        assert!(staleness.report(now, 1));
        assert!(!staleness.report(now, 0));
    }
}

#[tokio::test]
async fn target_count_includes_backoff_and_excludes_pending_trust() {
    let (_root, database, _service, inventory) = poll_fixture("TNA-303X").await;
    sqlx::query("UPDATE devices SET next_poll_at = unixepoch() + 120")
        .execute(database.pool())
        .await
        .unwrap();
    assert_eq!(inventory.due_polls(0).await.unwrap(), []);
    assert_eq!(inventory.pollable_target_count().await.unwrap(), 1);
    sqlx::query("UPDATE devices SET pending_fingerprint = zeroblob(32)")
        .execute(database.pool())
        .await
        .unwrap();
    assert_eq!(inventory.pollable_target_count().await.unwrap(), 0);
}
