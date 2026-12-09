use std::{cell::Cell, future::pending};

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
    let root = tempfile::tempdir().unwrap();
    let database = Database::open(&root.path().join("data/manager.sqlite"))
        .await
        .unwrap();
    let service = Service::open(database.pool()).await.unwrap();
    sqlx::raw_sql(
        "INSERT INTO sites (id, name) VALUES (1, 'Test site');
         INSERT INTO secret_versions (secret_id, version, state, generation, ciphertext)
             VALUES ('test-ap', 1, 'pending', 1, 'test');
         INSERT INTO devices (id, ip, site_id, vendor, model, role, secret_id, secret_version)
             VALUES (1, '192.0.2.10', 1, 'tachyon', 'TNA-303X', 'ap', 'test-ap', 1);",
    )
    .execute(database.pool())
    .await
    .unwrap();

    let start = clock();
    let elapsed = Duration::from_millis(9_950);
    let after_claim = Instant::now();
    let request = LeaseRequest::new(
        "test-poll",
        ClockReading {
            monotonic: after_claim.into_std().checked_sub(elapsed).unwrap(),
            ..start
        },
        start.utc_ms + 10_000,
    )
    .unwrap();
    let lease = service
        .queue()
        .claim_poll(1, 0, "1", &request, || ClockReading {
            monotonic: after_claim.into_std(),
            utc_ms: start.utc_ms + 9_950,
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
