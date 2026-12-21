use std::{
    cell::Cell,
    future::pending,
    sync::atomic::{AtomicUsize, Ordering},
};

use sqlx::{QueryBuilder, Sqlite, SqlitePool};
use tokio::{sync::oneshot, time::timeout};

use super::*;
use crate::{
    admission::Service, bootstrap::storage::Database, queue::ClockReading,
    read_contract::ReadError, recovery::SecretStore,
};

#[test]
fn peer_address_requires_unicast() {
    for address in [
        "127.0.0.1",
        "0.0.0.0",
        "224.0.0.1",
        "255.255.255.255",
        "::1",
        "::",
        "ff02::1",
    ] {
        let address = address.parse::<IpAddr>().unwrap();
        assert!(!is_unicast_peer_address(address), "accepted {address}");
    }

    assert!(is_unicast_peer_address("192.0.2.1".parse().unwrap()));
}

#[test]
fn bench_observe_reason_is_redacted_and_identifies_the_result() {
    assert_eq!(
        observe_reason(&PollResult::Failed(ReadError::IdentityMismatch), false),
        "observe:failed:identity_mismatch"
    );
    assert_eq!(
        observe_reason(&PollResult::TrustPending([0; 32]), false),
        "observe:trust_pending:trust_pending"
    );
}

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

async fn add_move_cpe(pool: &SqlitePool, old_ip: &str, serial: &str, mac: &str) -> i64 {
    let secret_id = format!("move-cpe-{serial}");
    sqlx::query(
        "INSERT INTO secret_versions (secret_id, version, state, generation, ciphertext)
         VALUES (?, 1, 'verified', 1, 'fixture')",
    )
    .bind(&secret_id)
    .execute(pool)
    .await
    .unwrap();
    let id = sqlx::query_scalar(
        "INSERT INTO devices
             (ip, site_id, vendor, model, role, parent_device_id, secret_id, secret_version,
              verified_serial, pinned_fingerprint)
         VALUES (?, 1, 'tachyon', 'TNA-303X', 'cpe', 1, ?, 1, ?, zeroblob(32))
         RETURNING id",
    )
    .bind(old_ip)
    .bind(secret_id)
    .bind(serial)
    .fetch_one(pool)
    .await
    .unwrap();
    sqlx::query("INSERT INTO device_radio_macs (device_id, mac) VALUES (?, ?)")
        .bind(id)
        .bind(mac)
        .execute(pool)
        .await
        .unwrap();
    id
}

fn move_peer(mac: &str, ipv4: Option<&str>) -> AssociatedPeer {
    AssociatedPeer {
        mac: mac.into(),
        ipv4: ipv4.map(str::to_owned),
        model: Some("TNA-303X".into()),
        firmware: None,
        system_name: None,
    }
}

async fn run_fake_reconciliation(
    inventory: &Inventory,
    ap: &PollDevice,
    peers: &[AssociatedPeer],
    identities: std::collections::HashMap<i64, (String, String)>,
) -> Vec<i64> {
    let mut reads = Vec::new();
    let mut fake_read = |target: PollDevice, _deadline: Instant| {
        let identity = identities.get(&target.id).cloned();
        reads.push(target.id);
        async move {
            let (serial, mac) = identity.ok_or(ReadError::IdentityMismatch)?;
            Ok(ReadOutcome::Verified {
                identity: crate::read_contract::Identity {
                    model: "TNA-303X".into(),
                    serial,
                    role: crate::read_contract::Role::Cpe,
                    firmware: "fixture-version".into(),
                    interface_macs: vec![mac],
                    peers: None,
                },
                observed_at: jiff::Timestamp::now(),
            })
        }
    };
    reconcile_ap_peers(
        inventory,
        ap,
        peers,
        Instant::now() + Duration::from_secs(10),
        &mut fake_read,
        |_address, _deadline| async { cpe_onboarding::NewPeerProbe::Unreachable },
    )
    .await
    .unwrap();
    reads
}

async fn cpe_location(pool: &SqlitePool, id: i64) -> (String, Option<i64>) {
    sqlx::query_as("SELECT ip, parent_device_id FROM devices WHERE id = ?")
        .bind(id)
        .fetch_one(pool)
        .await
        .unwrap()
}

async fn full_device_row(pool: &SqlitePool, id: i64) -> Vec<Option<String>> {
    let columns: Vec<String> =
        sqlx::query_scalar("SELECT name FROM pragma_table_xinfo('devices') ORDER BY cid")
            .fetch_all(pool)
            .await
            .unwrap();
    let mut query = QueryBuilder::<Sqlite>::new("SELECT ");
    for (index, name) in columns.iter().enumerate() {
        if index > 0 {
            query.push(", ");
        }
        query
            .push("quote(\"")
            .push(name.replace('"', "\"\""))
            .push("\")");
    }
    let row = query
        .push(" FROM devices WHERE id = ")
        .push_bind(id)
        .build()
        .fetch_one(pool)
        .await
        .unwrap();
    (0..columns.len())
        .map(|index| sqlx::Row::try_get(&row, index).unwrap())
        .collect()
}

async fn reconciliation_fixture() -> (tempfile::TempDir, Database, Inventory, PollDevice) {
    let (root, database, _service, inventory) = poll_fixture("TNA-303X").await;
    let ap = inventory.poll_device(1, 0).await.unwrap().unwrap();
    (root, database, inventory, ap)
}

fn fake_identities(
    entries: &[(i64, &str, &str)],
) -> std::collections::HashMap<i64, (String, String)> {
    entries
        .iter()
        .map(|(id, serial, mac)| (*id, ((*serial).into(), (*mac).into())))
        .collect()
}

async fn assert_deferred_and_valid_processed(
    database: &Database,
    inventory: &Inventory,
    ap: &PollDevice,
    deferred: &[i64],
    valid: (i64, &str),
    peers: &[AssociatedPeer],
    identities: std::collections::HashMap<i64, (String, String)>,
) {
    let mut before = Vec::new();
    for id in deferred {
        before.push(full_device_row(database.pool(), *id).await);
    }
    let reads = run_fake_reconciliation(inventory, ap, peers, identities).await;
    for (id, old_row) in deferred.iter().zip(before) {
        assert_eq!(full_device_row(database.pool(), *id).await, old_row);
    }
    assert_eq!(
        cpe_location(database.pool(), valid.0).await,
        (valid.1.into(), Some(ap.id))
    );
    assert!(reads.contains(&valid.0));
}

#[tokio::test]
async fn peer_without_ipv4_defers_only_its_cpe() {
    let (_root, database, inventory, ap) = reconciliation_fixture().await;
    let deferred = add_move_cpe(
        database.pool(),
        "192.0.2.10",
        "deferred-no-ip",
        "02:00:00:00:00:10",
    )
    .await;
    let valid = add_move_cpe(
        database.pool(),
        "192.0.2.11",
        "valid-no-ip",
        "02:00:00:00:00:11",
    )
    .await;
    let peers = [
        move_peer("02:00:00:00:00:10", None),
        move_peer("02:00:00:00:00:11", Some("192.0.2.41")),
    ];
    assert_deferred_and_valid_processed(
        &database,
        &inventory,
        &ap,
        &[deferred],
        (valid, "192.0.2.41"),
        &peers,
        fake_identities(&[(valid, "valid-no-ip", "02:00:00:00:00:11")]),
    )
    .await;
}

#[tokio::test]
async fn peer_with_invalid_ipv4_defers_only_its_cpe() {
    let (_root, database, inventory, ap) = reconciliation_fixture().await;
    let deferred = add_move_cpe(
        database.pool(),
        "192.0.2.12",
        "deferred-bad-ip",
        "02:00:00:00:00:12",
    )
    .await;
    let valid = add_move_cpe(
        database.pool(),
        "192.0.2.13",
        "valid-bad-ip",
        "02:00:00:00:00:13",
    )
    .await;
    let peers = [
        move_peer("02:00:00:00:00:12", Some("not-an-ip")),
        move_peer("02:00:00:00:00:13", Some("192.0.2.42")),
    ];
    assert_deferred_and_valid_processed(
        &database,
        &inventory,
        &ap,
        &[deferred],
        (valid, "192.0.2.42"),
        &peers,
        fake_identities(&[(valid, "valid-bad-ip", "02:00:00:00:00:13")]),
    )
    .await;
}

#[tokio::test]
async fn ambiguous_radio_mac_defers_matching_cpes_only() {
    let (_root, database, inventory, ap) = reconciliation_fixture().await;
    let first = add_move_cpe(
        database.pool(),
        "192.0.2.14",
        "ambiguous-one",
        "02:00:00:00:00:14",
    )
    .await;
    let second = add_move_cpe(
        database.pool(),
        "192.0.2.15",
        "ambiguous-two",
        "02:00:00:00:00:14",
    )
    .await;
    let valid = add_move_cpe(
        database.pool(),
        "192.0.2.16",
        "valid-ambiguous",
        "02:00:00:00:00:16",
    )
    .await;
    let peers = [
        move_peer("02:00:00:00:00:14", Some("192.0.2.44")),
        move_peer("02:00:00:00:00:16", Some("192.0.2.46")),
    ];
    assert_deferred_and_valid_processed(
        &database,
        &inventory,
        &ap,
        &[first, second],
        (valid, "192.0.2.46"),
        &peers,
        fake_identities(&[(valid, "valid-ambiguous", "02:00:00:00:00:16")]),
    )
    .await;
}

#[tokio::test]
async fn identity_mismatch_defers_only_its_cpe() {
    let (_root, database, inventory, ap) = reconciliation_fixture().await;
    let deferred = add_move_cpe(
        database.pool(),
        "192.0.2.17",
        "saved-serial",
        "02:00:00:00:00:17",
    )
    .await;
    let valid = add_move_cpe(
        database.pool(),
        "192.0.2.18",
        "valid-mismatch",
        "02:00:00:00:00:18",
    )
    .await;
    let peers = [
        move_peer("02:00:00:00:00:17", Some("192.0.2.47")),
        move_peer("02:00:00:00:00:18", Some("192.0.2.48")),
    ];
    assert_deferred_and_valid_processed(
        &database,
        &inventory,
        &ap,
        &[deferred],
        (valid, "192.0.2.48"),
        &peers,
        fake_identities(&[
            (deferred, "wrong-serial", "02:00:00:00:00:17"),
            (valid, "valid-mismatch", "02:00:00:00:00:18"),
        ]),
    )
    .await;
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
                Ok(PollOutcome::Unverified("fake"))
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
        PollOutcome::Unverified(_),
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

#[test]
fn cpe_move_identity_requires_saved_serial_and_a_matching_interface_mac() {
    let mut identity = crate::read_contract::Identity {
        model: "TNA-303X".into(),
        serial: "fixture-serial".into(),
        role: crate::read_contract::Role::Cpe,
        firmware: "fixture-version".into(),
        interface_macs: vec!["02:00:00:00:00:01".into()],
        peers: None,
    };
    assert!(identity_confirms_peer(
        &identity,
        "fixture-serial",
        "02:00:00:00:00:01"
    ));
    assert!(!identity_confirms_peer(
        &identity,
        "different-serial",
        "02:00:00:00:00:01"
    ));
    identity.interface_macs.clear();
    assert!(!identity_confirms_peer(
        &identity,
        "fixture-serial",
        "02:00:00:00:00:01"
    ));
}

async fn onboarding_fixture() -> (tempfile::TempDir, Database, Inventory, PollDevice) {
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
    let key = store.setup(false).await.unwrap();
    store
        .verify(&key, &crate::auth::Admin::for_test())
        .await
        .unwrap();
    let version = store
        .stage_secret("test-ap", br#"{"username":"ap-user","password":"ap-pass"}"#)
        .await
        .unwrap();
    let inventory = Inventory::new(store, watch::channel(()).0);
    sqlx::raw_sql("INSERT INTO sites (id, name) VALUES (1, 'Test site');")
        .execute(database.pool())
        .await
        .unwrap();
    sqlx::query(
        "INSERT INTO devices (id, ip, site_id, vendor, model, role, secret_id, secret_version)
         VALUES (1, '192.0.2.1', 1, 'Tachyon', 'TNA-303X', 'ap', 'test-ap', ?)",
    )
    .bind(version)
    .execute(database.pool())
    .await
    .unwrap();
    let ap = inventory.poll_device(1, 0).await.unwrap().unwrap();
    (root, database, inventory, ap)
}

fn verified_probe(pin: [u8; 32], serial: &str, mac: &str) -> cpe_onboarding::NewPeerProbe {
    cpe_onboarding::NewPeerProbe::Verified {
        pin,
        identity: crate::read_contract::Identity {
            model: "TNA-301".into(),
            serial: serial.into(),
            role: crate::read_contract::Role::Cpe,
            firmware: "fixture-version".into(),
            interface_macs: vec![mac.into()],
            peers: None,
        },
        discovered: None,
        observed_at: jiff::Timestamp::now(),
    }
}

#[test]
fn cpe_network_probe_requires_private_or_cgnat_address_distinct_from_bind_ip() {
    let bind_ip = Some("::ffff:10.0.0.9".parse().unwrap());
    for ip in [
        "198.51.100.10",
        "169.254.169.254",
        "127.0.0.1",
        "::ffff:127.0.0.1",
        "0.0.0.0",
        "224.0.0.1",
        "255.255.255.255",
        "10.0.0.9",
        "fd00::1",
    ] {
        assert!(
            super::cpe_management_address(ip.parse().unwrap(), bind_ip).is_none(),
            "{ip}"
        );
    }
    for ip in [
        "10.0.0.8",
        "172.31.2.3",
        "192.168.1.1",
        "100.64.0.1",
        "100.127.255.254",
    ] {
        assert!(
            super::cpe_management_address(ip.parse().unwrap(), bind_ip).is_some(),
            "{ip}"
        );
    }
}

#[tokio::test]
async fn trusted_ap_poll_onboards_new_cpe_with_captured_pin() {
    let (_root, database, inventory, ap) = onboarding_fixture().await;
    let peers = [move_peer("02:00:00:00:00:61", Some("192.0.2.61"))];
    reconcile_ap_peers(
        &inventory,
        &ap,
        &peers,
        Instant::now() + Duration::from_secs(10),
        |_target, _deadline| async { panic!("existing CPE read must not run for a new peer") },
        |_address, _deadline| async {
            verified_probe([9_u8; 32], "new-serial", "02:00:00:00:00:61")
        },
    )
    .await
    .unwrap();
    let row: (
        String,
        i64,
        Option<i64>,
        String,
        String,
        Option<String>,
        Option<String>,
    ) = sqlx::query_as(
        "SELECT ip, site_id, parent_device_id, vendor, model, verified_serial, firmware_version
             FROM devices WHERE role = 'cpe'",
    )
    .fetch_one(database.pool())
    .await
    .unwrap();
    assert_eq!(row.0, "192.0.2.61");
    assert_eq!(row.1, ap.site_id);
    assert_eq!(row.2, Some(ap.id));
    assert_eq!(row.4, "TNA-301");
    assert_eq!(row.5.as_deref(), Some("new-serial"));
    assert_eq!(row.6.as_deref(), Some("fixture-version"));
    let pin: Vec<u8> =
        sqlx::query_scalar("SELECT pinned_fingerprint FROM devices WHERE role = 'cpe'")
            .fetch_one(database.pool())
            .await
            .unwrap();
    assert_eq!(pin, vec![9_u8; 32]);
    let macs: i64 = sqlx::query_scalar("SELECT count(*) FROM device_radio_macs")
        .fetch_one(database.pool())
        .await
        .unwrap();
    assert_eq!(macs, 1);
    let audit: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM audit_events WHERE action = 'cpe.auto_discovered'",
    )
    .fetch_one(database.pool())
    .await
    .unwrap();
    assert_eq!(audit, 1);
}

#[tokio::test]
async fn auth_failed_new_cpe_is_created_linked_once() {
    let (_root, database, inventory, ap) = onboarding_fixture().await;
    let peers = [move_peer("02:00:00:00:00:62", Some("192.0.2.62"))];
    for _ in 0..2 {
        reconcile_ap_peers(
            &inventory,
            &ap,
            &peers,
            Instant::now() + Duration::from_secs(10),
            |_target, _deadline| async { panic!("existing CPE read must not run") },
            |_address, _deadline| async {
                cpe_onboarding::NewPeerProbe::AuthenticationFailed { pin: [5_u8; 32] }
            },
        )
        .await
        .unwrap();
    }
    let row: (Option<i64>, Option<String>, Option<Vec<u8>>, String, String) = sqlx::query_as(
        "SELECT parent_device_id, last_error, pinned_fingerprint, vendor, model
         FROM devices WHERE role = 'cpe'",
    )
    .fetch_one(database.pool())
    .await
    .unwrap();
    assert_eq!(row.0, Some(ap.id));
    assert_eq!(row.1.as_deref(), Some("authentication_failed"));
    assert_eq!(row.2, Some(vec![5_u8; 32]));
    // Placeholder identity: a later credential rotation must re-discover
    // the real vendor/model instead of failing verification forever.
    assert_eq!(row.3, "unknown");
    assert_eq!(row.4, "unknown");
    let hint: String = sqlx::query_scalar("SELECT model FROM ap_peer_hints")
        .fetch_one(database.pool())
        .await
        .unwrap();
    assert_eq!(hint, "TNA-303X");
    let count: i64 = sqlx::query_scalar("SELECT count(*) FROM devices WHERE role = 'cpe'")
        .fetch_one(database.pool())
        .await
        .unwrap();
    assert_eq!(count, 1);
    let audit: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM audit_events WHERE action = 'cpe.auto_discovered_auth_failed'",
    )
    .fetch_one(database.pool())
    .await
    .unwrap();
    assert_eq!(audit, 1);
}

#[tokio::test]
async fn existing_unverified_peer_hints_refresh_without_probe_budget() {
    let (_root, database, inventory, ap) = onboarding_fixture().await;
    let mut peer = move_peer("02:00:00:00:00:62", Some("192.0.2.62"));
    reconcile_ap_peers(
        &inventory,
        &ap,
        std::slice::from_ref(&peer),
        Instant::now() + Duration::from_secs(10),
        |_target, _deadline| async { panic!("existing CPE read must not run") },
        |_address, _deadline| async {
            cpe_onboarding::NewPeerProbe::AuthenticationFailed { pin: [5_u8; 32] }
        },
    )
    .await
    .unwrap();

    for firmware in ["old-placeholder", "updated-firmware"] {
        peer.firmware = Some(firmware.into());
        if firmware == "old-placeholder" {
            sqlx::query("DELETE FROM ap_peer_hints")
                .execute(database.pool())
                .await
                .unwrap();
        }
        let mut peers = (0..cpe_onboarding::MAX_NEW_CPES_PER_POLL)
            .map(|index| {
                move_peer(
                    &format!("02:00:00:00:00:{:02x}", 80 + index),
                    Some(&format!("192.0.2.{}", 80 + index)),
                )
            })
            .collect::<Vec<_>>();
        peers.push(peer.clone());
        reconcile_ap_peers(
            &inventory,
            &ap,
            &peers,
            Instant::now() + Duration::from_secs(10),
            |_target, _deadline| async { panic!("existing CPE read must not run") },
            |address, _deadline| async move {
                assert_ne!(address.to_string(), "192.0.2.62");
                cpe_onboarding::NewPeerProbe::Unreachable
            },
        )
        .await
        .unwrap();
        let hint: String = sqlx::query_scalar("SELECT firmware FROM ap_peer_hints")
            .fetch_one(database.pool())
            .await
            .unwrap();
        assert_eq!(hint, firmware);
    }
}

#[tokio::test]
async fn onboarding_cap_bounds_new_cpes_per_poll_and_skips_existing() {
    let (_root, database, inventory, ap) = onboarding_fixture().await;
    let existing = add_move_cpe(
        database.pool(),
        "192.0.2.70",
        "existing-serial",
        "02:00:00:00:00:70",
    )
    .await;
    let mut peers = vec![move_peer("02:00:00:00:00:70", Some("192.0.2.71"))];
    for index in 0..(cpe_onboarding::MAX_NEW_CPES_PER_POLL + 2) {
        peers.push(move_peer(
            &format!("02:00:00:00:00:{:02x}", 80 + index),
            Some(&format!("192.0.2.{}", 80 + index)),
        ));
    }
    let reads = {
        let mut fake_read = |_target: PollDevice, _deadline: Instant| async move {
            Ok(ReadOutcome::Verified {
                identity: crate::read_contract::Identity {
                    model: "TNA-303X".into(),
                    serial: "existing-serial".into(),
                    role: crate::read_contract::Role::Cpe,
                    firmware: "fixture-version".into(),
                    interface_macs: vec!["02:00:00:00:00:70".into()],
                    peers: None,
                },
                observed_at: jiff::Timestamp::now(),
            })
        };
        let counter = Arc::new(AtomicUsize::new(0));
        let probe_counter = counter.clone();
        let mut probe = move |address: IpAddr, _deadline: Instant| {
            let count = probe_counter.fetch_add(1, Ordering::SeqCst) + 1;
            let serial = format!("serial-{address}");
            let mac = format!("02:00:00:00:00:{:02x}", 79 + count);
            async move { verified_probe([3_u8; 32], &serial, &mac) }
        };
        reconcile_ap_peers(
            &inventory,
            &ap,
            &peers,
            Instant::now() + Duration::from_secs(10),
            &mut fake_read,
            &mut probe,
        )
        .await
        .unwrap();
        counter.load(Ordering::SeqCst)
    };
    assert_eq!(
        cpe_location(database.pool(), existing).await.0,
        "192.0.2.71"
    );
    assert_eq!(reads, cpe_onboarding::MAX_NEW_CPES_PER_POLL);
    let count: i64 = sqlx::query_scalar("SELECT count(*) FROM devices WHERE role = 'cpe'")
        .fetch_one(database.pool())
        .await
        .unwrap();
    assert_eq!(
        count,
        1 + i64::try_from(cpe_onboarding::MAX_NEW_CPES_PER_POLL).unwrap()
    );
}

#[tokio::test]
async fn ip_owned_by_another_device_blocks_onboarding_before_probe() {
    let (_root, database, inventory, ap) = onboarding_fixture().await;
    // The peer reports the AP's own IP: onboarding must stop at the
    // blocker check and never probe the address.
    let peers = [move_peer("02:00:00:00:00:63", Some("192.0.2.1"))];
    let probes = Arc::new(AtomicUsize::new(0));
    let probe_count = probes.clone();
    reconcile_ap_peers(
        &inventory,
        &ap,
        &peers,
        Instant::now() + Duration::from_secs(10),
        |_target, _deadline| async { panic!("existing CPE read must not run") },
        move |_address, _deadline| {
            probe_count.fetch_add(1, Ordering::SeqCst);
            async { cpe_onboarding::NewPeerProbe::Unreachable }
        },
    )
    .await
    .unwrap();
    assert_eq!(probes.load(Ordering::SeqCst), 0);
    let count: i64 = sqlx::query_scalar("SELECT count(*) FROM devices WHERE role = 'cpe'")
        .fetch_one(database.pool())
        .await
        .unwrap();
    assert_eq!(count, 0);
}

#[tokio::test]
async fn unreachable_probes_consume_onboarding_cap_budget() {
    let (_root, _database, inventory, ap) = onboarding_fixture().await;
    let mut peers = Vec::new();
    for index in 0..=cpe_onboarding::MAX_NEW_CPES_PER_POLL {
        peers.push(move_peer(
            &format!("02:00:00:00:00:{:02x}", 90 + index),
            Some(&format!("192.0.2.{}", 90 + index)),
        ));
    }
    let probes = Arc::new(AtomicUsize::new(0));
    let probe_count = probes.clone();
    reconcile_ap_peers(
        &inventory,
        &ap,
        &peers,
        Instant::now() + Duration::from_secs(10),
        |_target, _deadline| async { panic!("existing CPE read must not run") },
        move |_address, _deadline| {
            probe_count.fetch_add(1, Ordering::SeqCst);
            async { cpe_onboarding::NewPeerProbe::Unreachable }
        },
    )
    .await
    .unwrap();
    assert_eq!(
        probes.load(Ordering::SeqCst),
        cpe_onboarding::MAX_NEW_CPES_PER_POLL
    );
}

#[tokio::test]
async fn verified_cpe_without_interface_macs_onboards_on_ap_reported_mac() {
    let (_root, database, inventory, ap) = onboarding_fixture().await;
    let peers = [move_peer("02:00:00:00:00:64", Some("192.0.2.64"))];
    reconcile_ap_peers(
        &inventory,
        &ap,
        &peers,
        Instant::now() + Duration::from_secs(10),
        |_target, _deadline| async { panic!("existing CPE read must not run") },
        |_address, _deadline| async {
            cpe_onboarding::NewPeerProbe::Verified {
                pin: [4_u8; 32],
                identity: crate::read_contract::Identity {
                    model: "Wave-Nano".into(),
                    serial: "no-mac-serial".into(),
                    role: crate::read_contract::Role::Cpe,
                    firmware: "fixture-version".into(),
                    interface_macs: Vec::new(),
                    peers: None,
                },
                discovered: Some(crate::read_contract::DiscoveredIdentity {
                    vendor: "ubiquiti".into(),
                    model: "Wave-Nano".into(),
                    role: crate::read_contract::Role::Cpe,
                }),
                observed_at: jiff::Timestamp::now(),
            }
        },
    )
    .await
    .unwrap();
    let row: (String, String, Option<String>) =
        sqlx::query_as("SELECT vendor, model, verified_serial FROM devices WHERE role = 'cpe'")
            .fetch_one(database.pool())
            .await
            .unwrap();
    assert_eq!(row.0, "ubiquiti");
    assert_eq!(row.1, "Wave-Nano");
    assert_eq!(row.2.as_deref(), Some("no-mac-serial"));
    let macs: i64 = sqlx::query_scalar("SELECT count(*) FROM device_radio_macs")
        .fetch_one(database.pool())
        .await
        .unwrap();
    assert_eq!(macs, 1);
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

#[tokio::test]
async fn reconcile_counts_each_peer_outcome() {
    let (_root, database, inventory, ap) = onboarding_fixture().await;
    let existing = add_move_cpe(
        database.pool(),
        "192.0.2.20",
        "known-serial",
        "02:00:00:00:00:20",
    )
    .await;
    let peers = [
        move_peer("02:00:00:00:00:21", None),
        move_peer("02:00:00:00:00:22", Some("192.0.2.22")),
        move_peer("02:00:00:00:00:23", Some("192.0.2.23")),
        move_peer("02:00:00:00:00:24", Some("192.0.2.24")),
        move_peer("02:00:00:00:00:20", Some("192.0.2.120")),
    ];
    let identities = fake_identities(&[(existing, "known-serial", "02:00:00:00:00:20")]);
    let counts = super::peers::reconcile_ap_peers_counted(
        &inventory,
        &ap,
        &peers,
        Instant::now() + Duration::from_secs(10),
        |target: PollDevice, _deadline: Instant| {
            let (serial, mac) = identities
                .get(&target.id)
                .cloned()
                .expect("only the seeded CPE is read");
            async move {
                Ok(ReadOutcome::Verified {
                    identity: crate::read_contract::Identity {
                        model: "TNA-303X".into(),
                        serial,
                        role: crate::read_contract::Role::Cpe,
                        firmware: "fixture-version".into(),
                        interface_macs: vec![mac],
                        peers: None,
                    },
                    observed_at: jiff::Timestamp::now(),
                })
            }
        },
        |address: IpAddr, _deadline: Instant| async move {
            match address.to_string().as_str() {
                "192.0.2.22" => cpe_onboarding::NewPeerProbe::Unreachable,
                "192.0.2.23" => verified_probe([3_u8; 32], "mismatch-serial", "02:00:00:00:00:99"),
                _ => verified_probe([4_u8; 32], "new-serial", "02:00:00:00:00:24"),
            }
        },
    )
    .await
    .unwrap();
    assert_eq!(
        counts,
        super::peers::PeerReconcileCounts {
            total_peers: 5,
            onboarded: 1,
            auth_failed: 0,
            already_known: 1,
            relocated: 1,
            skipped_no_ipv4: 1,
            skipped_bad_mac: 0,
            skipped_duplicate_mac: 0,
            skipped_blocked: 0,
            skipped_unreachable: 1,
            skipped_mac_mismatch: 1,
            skipped_deadline: 0,
            skipped_cap: 0,
        }
    );
    assert_eq!(
        cpe_location(database.pool(), existing).await,
        ("192.0.2.120".into(), Some(ap.id))
    );
}

async fn ap_locator_fixture() -> (tempfile::TempDir, Database, Inventory, PollDevice) {
    let (root, database, _service, inventory) = poll_fixture("TNA-303X").await;
    sqlx::query(
        "UPDATE devices SET ip = '192.0.2.1', verified_serial = 'AP-SER-1',
             pinned_fingerprint = zeroblob(32), measured_status = 'offline',
             last_error = 'deadline' WHERE id = 1",
    )
    .execute(database.pool())
    .await
    .unwrap();
    let cpe_id = add_move_cpe(
        database.pool(),
        "192.0.2.10",
        "CPE-SER-1",
        "02:00:00:00:00:10",
    )
    .await;
    let cpe = inventory.poll_device(cpe_id, 0).await.unwrap().unwrap();
    (root, database, inventory, cpe)
}

fn fake_ap_identity(serial: &str, role: crate::read_contract::Role) -> ReadOutcome {
    ReadOutcome::Verified {
        identity: crate::read_contract::Identity {
            model: "TNA-303X".into(),
            serial: serial.into(),
            role,
            firmware: "fixture-version".into(),
            interface_macs: Vec::new(),
            peers: None,
        },
        observed_at: jiff::Timestamp::now(),
    }
}

async fn ap_ip(database: &Database) -> String {
    sqlx::query_scalar("SELECT ip FROM devices WHERE id = 1")
        .fetch_one(database.pool())
        .await
        .unwrap()
}

#[tokio::test]
async fn locator_relocates_missing_ap_from_cpe_peer_address() {
    let (_root, database, inventory, cpe) = ap_locator_fixture().await;
    let peers = [move_peer("02:00:00:00:00:aa", Some("192.0.2.99"))];
    let calls = Arc::new(AtomicUsize::new(0));
    let counter = calls.clone();
    let moved = ap_locator::locate_missing_ap_from_cpe(
        &inventory,
        &cpe,
        1,
        &peers,
        Instant::now() + Duration::from_secs(10),
        |_target, _deadline| {
            counter.fetch_add(1, Ordering::SeqCst);
            async { Ok(fake_ap_identity("AP-SER-1", crate::read_contract::Role::Ap)) }
        },
    )
    .await
    .unwrap();
    assert!(moved);
    assert_eq!(calls.load(Ordering::SeqCst), 1);
    assert_eq!(ap_ip(&database).await, "192.0.2.99");
    let row: (Option<String>, Option<String>, i64) = sqlx::query_as(
        "SELECT measured_status, last_error, next_poll_at FROM devices WHERE id = 1",
    )
    .fetch_one(database.pool())
    .await
    .unwrap();
    assert_eq!(row, (Some("online".into()), None, 0));
    let audits: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM audit_events WHERE action = 'ap.relocated' AND actor = ?",
    )
    .bind(format!("cpe-peer:{}", cpe.id))
    .fetch_one(database.pool())
    .await
    .unwrap();
    assert_eq!(audits, 1);
}

#[tokio::test]
async fn locator_rejects_wrong_serial_wrong_role_and_trust_pending() {
    let (_root, database, inventory, cpe) = ap_locator_fixture().await;
    let peers = [move_peer("02:00:00:00:00:aa", Some("192.0.2.99"))];
    let deadline = Instant::now() + Duration::from_secs(10);
    let wrong_serial = ap_locator::locate_missing_ap_from_cpe(
        &inventory,
        &cpe,
        1,
        &peers,
        deadline,
        |_target, _deadline| async {
            Ok(fake_ap_identity(
                "WRONG-SERIAL",
                crate::read_contract::Role::Ap,
            ))
        },
    )
    .await
    .unwrap();
    let wrong_role = ap_locator::locate_missing_ap_from_cpe(
        &inventory,
        &cpe,
        1,
        &peers,
        deadline,
        |_target, _deadline| async {
            Ok(fake_ap_identity(
                "AP-SER-1",
                crate::read_contract::Role::Cpe,
            ))
        },
    )
    .await
    .unwrap();
    let trust_pending = ap_locator::locate_missing_ap_from_cpe(
        &inventory,
        &cpe,
        1,
        &peers,
        deadline,
        |_target, _deadline| async { Ok(ReadOutcome::TrustPending([0; 32])) },
    )
    .await
    .unwrap();
    let cert_changed = ap_locator::locate_missing_ap_from_cpe(
        &inventory,
        &cpe,
        1,
        &peers,
        deadline,
        |_target, _deadline| async { Err(ReadError::CertificateChanged) },
    )
    .await
    .unwrap();
    assert!(!wrong_serial);
    assert!(!wrong_role);
    assert!(!trust_pending);
    assert!(!cert_changed);
    assert_eq!(ap_ip(&database).await, "192.0.2.1");
}

#[tokio::test]
async fn locator_skips_destination_owned_by_another_device_without_probing() {
    let (_root, database, inventory, cpe) = ap_locator_fixture().await;
    add_move_cpe(
        database.pool(),
        "192.0.2.99",
        "OTHER-SER-1",
        "02:00:00:00:00:99",
    )
    .await;
    let peers = [move_peer("02:00:00:00:00:aa", Some("192.0.2.99"))];
    let calls = Arc::new(AtomicUsize::new(0));
    let counter = calls.clone();
    let moved = ap_locator::locate_missing_ap_from_cpe(
        &inventory,
        &cpe,
        1,
        &peers,
        Instant::now() + Duration::from_secs(10),
        |_target, _deadline| {
            counter.fetch_add(1, Ordering::SeqCst);
            async { Ok(fake_ap_identity("AP-SER-1", crate::read_contract::Role::Ap)) }
        },
    )
    .await
    .unwrap();
    assert!(!moved);
    assert_eq!(calls.load(Ordering::SeqCst), 0);
    assert_eq!(ap_ip(&database).await, "192.0.2.1");
}

#[tokio::test]
async fn locator_does_not_probe_a_healthy_ap() {
    let (_root, database, inventory, cpe) = ap_locator_fixture().await;
    sqlx::query("UPDATE devices SET measured_status = 'online', last_error = NULL WHERE id = 1")
        .execute(database.pool())
        .await
        .unwrap();
    let peers = [move_peer("02:00:00:00:00:aa", Some("192.0.2.99"))];
    let calls = Arc::new(AtomicUsize::new(0));
    let counter = calls.clone();
    let moved = ap_locator::locate_missing_ap_from_cpe(
        &inventory,
        &cpe,
        1,
        &peers,
        Instant::now() + Duration::from_secs(10),
        |_target, _deadline| {
            counter.fetch_add(1, Ordering::SeqCst);
            async { Ok(fake_ap_identity("AP-SER-1", crate::read_contract::Role::Ap)) }
        },
    )
    .await
    .unwrap();
    assert!(!moved);
    assert_eq!(calls.load(Ordering::SeqCst), 0);
    assert_eq!(ap_ip(&database).await, "192.0.2.1");
}

#[tokio::test]
async fn locator_rejects_model_mismatch() {
    let (_root, database, inventory, cpe) = ap_locator_fixture().await;
    let peers = [move_peer("02:00:00:00:00:aa", Some("192.0.2.99"))];
    let moved = ap_locator::locate_missing_ap_from_cpe(
        &inventory,
        &cpe,
        1,
        &peers,
        Instant::now() + Duration::from_secs(10),
        |_target, _deadline| async {
            let mut outcome = fake_ap_identity("AP-SER-1", crate::read_contract::Role::Ap);
            if let ReadOutcome::Verified { identity, .. } = &mut outcome {
                identity.model = "TNA-301".into();
            }
            Ok(outcome)
        },
    )
    .await
    .unwrap();
    assert!(!moved);
    assert_eq!(ap_ip(&database).await, "192.0.2.1");
}

#[tokio::test]
async fn locator_enforces_four_probe_cap() {
    let (_root, database, inventory, cpe) = ap_locator_fixture().await;
    let peers: Vec<_> = (0..5)
        .map(|i| {
            move_peer(
                &format!("02:00:00:00:aa:{i:02x}"),
                Some(&format!("192.0.2.{}", 101 + i)),
            )
        })
        .collect();
    let calls = Arc::new(AtomicUsize::new(0));
    let counter = calls.clone();
    let moved = ap_locator::locate_missing_ap_from_cpe(
        &inventory,
        &cpe,
        1,
        &peers,
        Instant::now() + Duration::from_secs(10),
        |_target, _deadline| {
            counter.fetch_add(1, Ordering::SeqCst);
            async {
                Ok(fake_ap_identity(
                    "WRONG-SERIAL",
                    crate::read_contract::Role::Ap,
                ))
            }
        },
    )
    .await
    .unwrap();
    assert!(!moved);
    assert_eq!(calls.load(Ordering::SeqCst), 4);
    assert_eq!(ap_ip(&database).await, "192.0.2.1");
}

#[tokio::test]
#[allow(clippy::too_many_lines)]
async fn https_disabled_poll_saves_last_error_then_clears_when_https_returns() {
    use tokio::{
        io::{AsyncReadExt, AsyncWriteExt},
        net::TcpListener,
    };

    const CERT_PEM: &str = include_str!("../../../tests/fixtures/tls_probe/probe_cert.pem");
    const KEY_PEM: &str = include_str!("../../../tests/fixtures/tls_probe/probe_key.pem");
    fn pem_der(pem: &str) -> Vec<u8> {
        use base64::Engine as _;
        let body: String = pem
            .lines()
            .filter(|line| !line.starts_with("-----"))
            .collect();
        base64::engine::general_purpose::STANDARD
            .decode(body)
            .unwrap()
    }
    async fn claim_lease(service: &Service, utc_offset_ms: i64) -> (Lease, ClockReading) {
        let start = clock();
        let reading = ClockReading {
            utc_ms: start.utc_ms + utc_offset_ms,
            ..start
        };
        let request =
            LeaseRequest::new("test-poll", reading, reading.utc_ms + POLL_LEASE_MILLIS).unwrap();
        let lease = service
            .queue()
            .claim_poll(1, 0, "1", &request, || reading)
            .await
            .unwrap()
            .unwrap();
        (lease, reading)
    }
    async fn last_error(pool: &SqlitePool) -> Option<String> {
        sqlx::query_scalar("SELECT last_error FROM devices WHERE id = 1")
            .fetch_one(pool)
            .await
            .unwrap()
    }

    let (_root, database, service, inventory) = poll_fixture("TNA-303X").await;
    sqlx::query("UPDATE devices SET ip = '127.0.0.1' WHERE id = 1")
        .execute(database.pool())
        .await
        .unwrap();

    // HTTPS port closed; HTTP responder answers with a status line.
    let closed = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let closed_port = closed.local_addr().unwrap().port();
    drop(closed);
    let http_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let http_port = http_listener.local_addr().unwrap().port();
    // One responder serves both fallback probes below (Transport, then
    // Deadline).
    let http_server = tokio::spawn(async move {
        for _ in 0..2 {
            if let Ok((mut stream, _)) = http_listener.accept().await {
                let mut buf = [0_u8; 512];
                let _ = stream.read(&mut buf).await;
                let _ = stream.write_all(b"HTTP/1.0 200 OK\r\n\r\n").await;
            }
        }
    });

    let mut device = inventory.poll_device(1, 0).await.unwrap().unwrap();
    device.target_port = Some(closed_port);
    device.http_probe_port = Some(http_port);
    let deadline = Instant::now() + Duration::from_secs(15);
    let (at, result) = observe(&inventory, &device, deadline).await;
    assert!(matches!(
        result,
        PollResult::Failed(ReadError::HttpsDisabled)
    ));
    let (lease, reading) = claim_lease(&service, 0).await;
    inventory
        .record_poll_status(
            service.queue(),
            &lease,
            &device.fence(),
            at,
            &result,
            || reading,
        )
        .await
        .unwrap();
    assert_eq!(
        last_error(database.pool()).await.as_deref(),
        Some("https_disabled")
    );

    // Expired-deadline failure (a radio that drops port-443 SYNs hits
    // `Deadline`): the fallback must still run its own bounded HTTP
    // probe even though the poll deadline is already in the past.
    let expired = Instant::now() - Duration::from_secs(1);
    let (at, result) = observe(&inventory, &device, expired).await;
    assert!(matches!(
        result,
        PollResult::Failed(ReadError::HttpsDisabled)
    ));
    sqlx::query("UPDATE devices SET next_poll_at = 0 WHERE id = 1")
        .execute(database.pool())
        .await
        .unwrap();
    let (lease, reading) = claim_lease(&service, 89_000).await;
    inventory
        .record_poll_status(
            service.queue(),
            &lease,
            &device.fence(),
            at,
            &result,
            || reading,
        )
        .await
        .unwrap();
    assert_eq!(
        last_error(database.pool()).await.as_deref(),
        Some("https_disabled")
    );
    http_server.await.unwrap();

    // HTTPS comes back: a TLS handshake now reaches TrustPending and the
    // saved https_disabled error clears.
    let certs: Vec<_> = [pem_der(CERT_PEM)]
        .iter()
        .map(|der| rustls::pki_types::CertificateDer::from(der.clone()))
        .collect();
    let key = rustls::pki_types::PrivateKeyDer::try_from(pem_der(KEY_PEM)).unwrap();
    let mut config = rustls::ServerConfig::builder_with_protocol_versions(&[
        &rustls::version::TLS13,
        &rustls::version::TLS12,
    ])
    .with_no_client_auth()
    .with_single_cert(certs, key)
    .unwrap();
    config.alpn_protocols = vec![b"http/1.1".to_vec()];
    let acceptor = tokio_rustls::TlsAcceptor::from(Arc::new(config));
    let tls_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let tls_port = tls_listener.local_addr().unwrap().port();
    let tls_server = tokio::spawn(async move {
        if let Ok((stream, _)) = tls_listener.accept().await {
            let _ = acceptor.accept(stream).await;
        }
    });

    sqlx::query("UPDATE devices SET next_poll_at = 0 WHERE id = 1")
        .execute(database.pool())
        .await
        .unwrap();
    let mut device = inventory.poll_device(1, 0).await.unwrap().unwrap();
    device.target_port = Some(tls_port);
    let (at, result) = observe(&inventory, &device, deadline).await;
    assert!(matches!(result, PollResult::TrustPending(_)));
    let (lease, reading) = claim_lease(&service, 178_000).await;
    inventory
        .record_poll_status(
            service.queue(),
            &lease,
            &device.fence(),
            at,
            &result,
            || reading,
        )
        .await
        .unwrap();
    assert_eq!(
        last_error(database.pool()).await.as_deref(),
        Some("trust_pending")
    );
    tls_server.await.unwrap();
}

#[tokio::test]
async fn ssh_only_discovery_and_key_change_stay_on_the_approved_endpoint() {
    use crate::ssh::tests::Fake;
    check_ssh_discovery(Fake::routeros(), "CHR").await;
    check_ssh_discovery(Fake::hex_s(), "E60iUGS").await;
}

async fn check_ssh_discovery(fake: crate::ssh::tests::Fake, model: &str) {
    use crate::read_contract::Role;
    let (_root, database, inventory, _) = onboarding_fixture().await;
    let (ssh, pin) = fake.serve("SSH-2.0-ROSSSH").await;
    let http = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    http.set_nonblocking(true).unwrap();
    let tls = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let closed = tls.local_addr().unwrap().port();
    drop(tls);
    sqlx::query(
        "UPDATE devices SET ip = '127.0.0.1', vendor = 'unknown', model = 'unknown' WHERE id = 1",
    )
    .execute(database.pool())
    .await
    .unwrap();
    let mut device = inventory.poll_device(1, 0).await.unwrap().unwrap();
    device.target_port = Some(closed);
    device.ssh_probe_port = Some(ssh.port());
    device.http_probe_port = Some(http.local_addr().unwrap().port());
    let deadline = Instant::now() + Duration::from_secs(5);
    let (_, result) = observe(&inventory, &device, deadline).await;
    assert!(matches!(result, PollResult::SshTrustPending(found) if found == pin));
    assert_eq!(fake.logins.load(Ordering::Relaxed), 0);

    sqlx::query("UPDATE devices SET pin_transport = 'ssh', role = 'router', pinned_fingerprint = ? WHERE id = 1")
        .bind(pin.as_slice()).execute(database.pool()).await.unwrap();
    let mut device = inventory.poll_device(1, 0).await.unwrap().unwrap();
    assert_eq!(device.pin_transport, Transport::Ssh);
    device.target_port = Some(ssh.port());
    device.http_probe_port = Some(http.local_addr().unwrap().port());
    let (_, result) = observe(&inventory, &device, deadline).await;
    assert!(
        matches!(result, PollResult::Verified { discovered: Some(found), .. }
        if found.role == Role::Router && found.vendor == "mikrotik" && found.model == model)
    );
    assert_eq!(fake.logins.load(Ordering::Relaxed), 1);

    let (changed, new_pin) = fake.serve("SSH-2.0-ROSSSH").await;
    device.target_port = Some(changed.port());
    let (_, result) = observe(&inventory, &device, deadline).await;
    assert!(matches!(result, PollResult::CertificateChanged(Some(found)) if found == new_pin));
    assert_eq!(fake.logins.load(Ordering::Relaxed), 1);
    device.target_port = Some(closed);
    let (_, result) = observe(&inventory, &device, deadline).await;
    assert!(matches!(result, PollResult::Failed(ReadError::Transport)));
    assert!(matches!(http.accept(), Err(err) if err.kind() == std::io::ErrorKind::WouldBlock));
}

#[tokio::test]
async fn tls_refusal_and_pinned_transport_failure_never_probe_ssh_or_http() {
    use tokio::io::AsyncWriteExt;

    let (_root, database, inventory, _) = onboarding_fixture().await;
    sqlx::query(
        "UPDATE devices SET ip = '127.0.0.1', vendor = 'unknown', model = 'unknown' WHERE id = 1",
    )
    .execute(database.pool())
    .await
    .unwrap();
    let mut device = inventory.poll_device(1, 0).await.unwrap().unwrap();
    let other = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    other.set_nonblocking(true).unwrap();
    let port = other.local_addr().unwrap().port();
    device.ssh_probe_port = Some(port);
    device.http_probe_port = Some(port);
    let tls = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    device.target_port = Some(tls.local_addr().unwrap().port());
    let server = tokio::spawn(async move {
        let (mut stream, _) = tls.accept().await.unwrap();
        stream.write_all(b"invalid TLS response").await.unwrap();
    });
    let deadline = Instant::now() + Duration::from_secs(3);
    let (_, result) = observe(&inventory, &device, deadline).await;
    server.await.unwrap();
    assert!(matches!(result, PollResult::Failed(ReadError::Tls)));
    device.pinned_fingerprint = Some(vec![1; 32]);
    for vendor in ["unknown", "mikrotik"] {
        device.vendor = vendor.to_owned();
        let result = vendors::classify_failure(&device, deadline, ReadError::Transport).await;
        assert!(matches!(result, PollResult::Failed(ReadError::Transport)));
    }
    assert!(matches!(other.accept(), Err(err) if err.kind() == std::io::ErrorKind::WouldBlock));
}

#[tokio::test]
async fn cambium_ap_recognizes_and_relocates_its_cpe_after_site_sync() {
    use crate::cambium::tests::Fake;
    let (_root, database, inventory, _) = onboarding_fixture().await;
    sqlx::raw_sql(
        "UPDATE sites SET name = 'Unassigned';
        UPDATE devices SET vendor = 'Cambium', model = 'ePMP AX';",
    )
    .execute(database.pool())
    .await
    .unwrap();
    let ap_radio = Fake::start("AP", "moving_peer");
    let cpe_radio = Fake::start("SM", "status_mac");
    let ap = inventory.poll_device(1, 0).await.unwrap().unwrap();
    let ap_pin = ap_radio.discover(&ap.expected()).await;
    let mut expected = ap.expected();
    expected.role = crate::read_contract::Role::Cpe;
    let pin = cpe_radio.discover(&expected).await;
    let mut saved_id = None;
    for round in 1..=3 {
        let ap = inventory.poll_device(1, 0).await.unwrap().unwrap();
        let ReadOutcome::Verified { identity, .. } = ap_radio
            .poll(&ap.expected(), Some(ap_pin))
            .await
            .unwrap()
            .outcome
        else {
            unreachable!()
        };
        let peers = identity.peers.unwrap();
        let counts = super::peers::reconcile_ap_peers_counted(
            &inventory,
            &ap,
            &peers,
            Instant::now() + Duration::from_secs(10),
            |target, _| {
                assert_eq!(round, 3);
                assert_eq!(target.ip, "192.0.2.20");
                assert_eq!(target.pinned_fingerprint.as_deref(), Some(pin.as_slice()));
                let radio = &cpe_radio;
                async move {
                    Ok(radio
                        .poll(&target.expected(), Some(pin))
                        .await
                        .unwrap()
                        .outcome)
                }
            },
            |_, _| async {
                assert_eq!(round, 1);
                let ReadOutcome::Verified {
                    identity,
                    observed_at,
                } = cpe_radio.poll(&expected, Some(pin)).await.unwrap().outcome
                else {
                    unreachable!()
                };
                assert_eq!(identity.interface_macs, ["02:aa:00:00:00:01"]);
                cpe_onboarding::NewPeerProbe::Verified {
                    pin,
                    identity,
                    discovered: None,
                    observed_at,
                }
            },
        )
        .await
        .unwrap();
        assert_eq!(counts.onboarded, usize::from(round == 1));
        assert_eq!(counts.already_known, usize::from(round > 1));
        assert_eq!(counts.skipped_blocked, 0);
        assert_eq!(counts.relocated, usize::from(round == 3));
        if round == 1 {
            saved_id = Some(sync_cambium_site(&database, ap.id).await);
        }
        let rows: Vec<(i64, String, i64, String)> = sqlx::query_as(
            "SELECT d.id, d.ip, d.parent_device_id, s.name FROM devices d
             JOIN sites s ON s.id = d.site_id WHERE d.role = 'cpe'",
        )
        .fetch_all(database.pool())
        .await
        .unwrap();
        let ip = if round == 3 {
            "192.0.2.20"
        } else {
            "192.0.2.10"
        };
        assert_eq!(
            rows,
            [(saved_id.unwrap(), ip.into(), ap.id, "tw-35".into())]
        );
    }
}

async fn sync_cambium_site(database: &Database, ap_id: i64) -> i64 {
    let id: i64 = sqlx::query_scalar("SELECT id FROM devices WHERE role = 'cpe'")
        .fetch_one(database.pool())
        .await
        .unwrap();

    let mut tx = database.pool().begin().await.unwrap();
    for (device, location) in [(id, "other"), (ap_id, "tw-35")] {
        crate::snapshots::apply_radio_identity(
            &mut tx,
            device,
            "cambium",
            &serde_json::json!({"snmpSystemLocation": location}),
        )
        .await
        .unwrap();
    }
    tx.commit().await.unwrap();
    id
}

#[cfg(feature = "bench")]
#[test]
fn bench_mac_relation_redacts_values_and_classifies_normalized_addresses() {
    assert_eq!(
        mac_relation("AA:BB:CC:DD:EE:10", "aa-bb-cc-dd-ee-10"),
        "equal_after_normalize"
    );
    assert_eq!(
        mac_relation("aa:bb:cc:dd:ee:10", "aa:bb:cc:dd:ee:17"),
        "last_octet_offset=7"
    );
    assert_eq!(
        mac_relation("aa:bb:cc:dd:ee:10", "00:11:22:33:44:55"),
        "different"
    );
}
