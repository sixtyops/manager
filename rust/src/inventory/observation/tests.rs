use std::{
    net::IpAddr,
    time::{Duration, Instant},
};

use sqlx::SqliteConnection;
use tempfile::TempDir;

use super::*;
use crate::{
    bootstrap::inventory::{
        Change,
        tests::{device as inventory_device, inventory},
    },
    queue::{ClaimEvent, LeaseRequest},
};

fn device(site_id: i64) -> DeviceInput {
    DeviceInput {
        model: "tna-301".into(),
        ..inventory_device(site_id)
    }
}

struct TestAudit;

impl ClaimAudit for TestAudit {
    fn record_claim(
        &self,
        _: &mut SqliteConnection,
        _: ClaimEvent<'_>,
    ) -> impl Future<Output = sqlx::Result<()>> {
        std::future::ready(Ok(()))
    }
}

struct Fixture {
    inventory: Inventory,
    actor: crate::auth::InventoryActor,
    queue: Queue<TestAudit>,
    fence: PollFence<'static>,
    now: ClockReading,
}

impl Fixture {
    async fn new(root: &TempDir) -> Self {
        let (inventory, actor, site_id) = inventory(root).await;
        let id = inventory
            .change(&actor, Change::SaveDevice(None, device(site_id)))
            .await
            .unwrap();
        let now = ClockReading {
            utc_ms: jiff::Timestamp::now().as_millisecond(),
            monotonic: Instant::now(),
        };
        let queue = Queue::new(inventory.store.database.clone(), TestAudit, || now)
            .await
            .unwrap();
        Self {
            inventory,
            actor,
            queue,
            now,
            fence: PollFence {
                device_id: id,
                revision: 0,
                site_id,
                ip: "192.0.2.31",
                secret_version: 1,
            },
        }
    }

    async fn claim(&self, cycle: i64) -> (Lease, ClockReading) {
        let now = ClockReading {
            utc_ms: self.now.utc_ms + cycle * 180_000,
            ..self.now
        };
        let request = LeaseRequest::new("test-poll", now, now.utc_ms + 10_000).unwrap();
        let lease = self
            .queue
            .claim_poll(
                self.fence.device_id,
                self.fence.revision,
                &self.fence.site_id.to_string(),
                &request,
                || now,
            )
            .await
            .unwrap()
            .unwrap();
        (lease, now)
    }

    async fn record(&self, lease: &Lease, now: ClockReading, at: i64, result: PollResult) -> bool {
        self.inventory
            .record_poll_status(&self.queue, lease, &self.fence, at, &result, || now)
            .await
            .unwrap()
            .applied
    }

    async fn approve(&mut self, pin: &Fingerprint) {
        self.inventory
            .approve_poll_pin(&Admin::for_test(), self.fence.device_id, pin)
            .await
            .unwrap();
        self.fence.revision += 1;
    }

    fn at(&self, seconds_ago: i64) -> i64 {
        self.now.utc_ms / 1000 - seconds_ago
    }

    async fn approve_first_pin(&mut self) {
        let pin = [1; 32];
        let (lease, now) = self.claim(0).await;
        assert!(
            self.record(&lease, now, self.at(10), PollResult::TrustPending(pin))
                .await
        );
        self.approve(&pin).await;
    }
}

fn proof(serial: &str) -> PollResult {
    PollResult::Verified(Identity {
        model: "TNA-301".into(),
        role: read_contract::Role::Ap,
        serial: serial.into(),
        firmware: "3.5".into(),
    })
}

#[tokio::test]
async fn poll_authentication_retry_stores_the_reported_delay_within_bounds() {
    for (reported, expected) in [(60, 120), (180, 180), (7200, 3600)] {
        let root = tempfile::tempdir().unwrap();
        let fixture = Fixture::new(&root).await;
        let (lease, now) = fixture.claim(0).await;
        let result = PollResult::Failed(ReadError::RetryAfter {
            delay: Duration::from_secs(reported),
        });
        assert!(fixture.record(&lease, now, fixture.at(0), result).await);
        let (scheduled_at, last_error, current_time): (i64, String, i64) = sqlx::query_as(
            "SELECT next_poll_at, last_error, unixepoch() FROM devices WHERE id = ?",
        )
        .bind(fixture.fence.device_id)
        .fetch_one(&fixture.inventory.store.database)
        .await
        .unwrap();
        assert!((fixture.at(0) + expected..=current_time + expected).contains(&scheduled_at));
        assert_eq!(last_error, "authentication_limited");
    }
}

#[tokio::test]
async fn verified_poll_can_follow_pin_discovery_in_the_same_second() {
    let root = tempfile::tempdir().unwrap();
    let mut fixture = Fixture::new(&root).await;
    let at = fixture.at(0);
    let pin = [1; 32];
    let (discovery, now) = fixture.claim(0).await;
    assert!(
        fixture
            .record(&discovery, now, at, PollResult::TrustPending(pin))
            .await
    );

    fixture.approve(&pin).await;
    let (verified, now) = fixture.claim(0).await;
    assert!(
        !fixture
            .record(&discovery, now, at, PollResult::TrustPending(pin))
            .await
    );
    assert!(fixture.record(&verified, now, at, proof("radio")).await);

    let saved: (String, i64, String) = sqlx::query_as(
        "SELECT measured_status, last_seen_at, verified_serial FROM devices WHERE id = ?",
    )
    .bind(fixture.fence.device_id)
    .fetch_one(&fixture.inventory.store.database)
    .await
    .unwrap();
    assert_eq!(saved, ("online".into(), at, "radio".into()));
    let id = fixture.fence.device_id;
    let revision = fixture.fence.revision;
    let cycle = now.utc_ms.div_euclid(90_000);
    let key = format!("poll:{id}:{revision}:{cycle}:0");
    assert_eq!(
        fixture
            .inventory
            .read_poll_commit::<TestAudit>(id, &key)
            .await
            .unwrap(),
        Some(PollCommit {
            applied: true,
            verified: true
        }),
    );
}

#[tokio::test]
async fn replacement_clears_status_and_trust_and_fences_old_claim() {
    let root = tempfile::tempdir().unwrap();
    let mut fixture = Fixture::new(&root).await;
    fixture.approve_first_pin().await;
    let (lease, now) = fixture.claim(1).await;
    assert!(
        fixture
            .record(&lease, now, fixture.at(9), proof("first"))
            .await
    );
    let (stale, now) = fixture.claim(2).await;
    let id = fixture.fence.device_id;
    let mut edit = device(fixture.fence.site_id);
    edit.ip = IpAddr::from([192, 0, 2, 32]);
    fixture
        .inventory
        .change(&fixture.actor, Change::SaveDevice(Some(id), edit))
        .await
        .unwrap();
    assert!(
        !fixture
            .record(&stale, now, fixture.at(8), proof("first"))
            .await
    );

    let cleared: bool = sqlx::query_scalar(
        "SELECT measured_status IS NULL AND observed_at IS NULL AND last_seen_at IS NULL
             AND verified_serial IS NULL AND firmware_version IS NULL AND last_error IS NULL
             AND pinned_fingerprint IS NULL AND pending_fingerprint IS NULL AND pin_approved_by IS NULL
             AND pin_approved_at IS NULL AND last_poll_operation_key IS NULL FROM devices WHERE id = ?",
    ).bind(id).fetch_one(&fixture.inventory.store.database).await.unwrap();
    assert!(cleared);

    fixture.fence.revision += 1;
    fixture.fence.secret_version += 1;
    fixture.fence.ip = "192.0.2.32";
    let (lease, now) = fixture.claim(3).await;
    let new_pin = [2; 32];
    assert!(
        fixture
            .record(
                &lease,
                now,
                fixture.at(7),
                PollResult::TrustPending(new_pin)
            )
            .await
    );
    fixture.approve(&new_pin).await;
    let (lease, now) = fixture.claim(4).await;
    assert!(
        fixture
            .record(&lease, now, fixture.at(6), proof("replacement"))
            .await
    );
    let serial: String = sqlx::query_scalar("SELECT verified_serial FROM devices WHERE id = ?")
        .bind(id)
        .fetch_one(&fixture.inventory.store.database)
        .await
        .unwrap();
    assert_eq!(serial, "replacement");
}

#[tokio::test]
async fn credential_edit_keeps_serial_and_bad_proof_cannot_promote() {
    let root = tempfile::tempdir().unwrap();
    let mut fixture = Fixture::new(&root).await;
    fixture.approve_first_pin().await;
    let (lease, now) = fixture.claim(1).await;
    assert!(
        fixture
            .record(&lease, now, fixture.at(9), proof("original"))
            .await
    );

    let mut edit = device(fixture.fence.site_id);
    edit.model = "TNA-301".into();
    fixture
        .inventory
        .change(
            &fixture.actor,
            Change::SaveDevice(Some(fixture.fence.device_id), edit),
        )
        .await
        .unwrap();
    fixture.fence.revision += 1;
    fixture.fence.secret_version += 1;
    let (lease, now) = fixture.claim(2).await;
    assert!(
        fixture
            .record(&lease, now, fixture.at(8), proof("unexpected"))
            .await
    );
    let saved: (String, String, String, String, i64, String) = sqlx::query_as(
        "SELECT measured_status, last_error, verified_serial, firmware_version, last_seen_at, state
         FROM devices JOIN secret_versions ON
             devices.secret_id = secret_versions.secret_id AND secret_version = version",
    )
    .fetch_one(&fixture.inventory.store.database)
    .await
    .unwrap();
    assert_eq!(
        saved,
        (
            "offline".into(),
            "identity_mismatch".into(),
            "original".into(),
            "3.5".into(),
            fixture.at(9),
            "pending".into()
        )
    );
}

#[tokio::test]
async fn certificate_change_requires_matching_audited_approval() {
    let root = tempfile::tempdir().unwrap();
    let mut fixture = Fixture::new(&root).await;
    fixture.approve_first_pin().await;
    let (lease, now) = fixture.claim(1).await;
    let pin = [2; 32];
    assert!(
        fixture
            .record(
                &lease,
                now,
                fixture.at(9),
                PollResult::CertificateChanged(Some(pin))
            )
            .await
    );
    let id = fixture.fence.device_id;
    let admin = Admin::for_test();
    assert!(matches!(
        fixture
            .inventory
            .approve_poll_pin(&admin, id, &[3; 32])
            .await,
        Err(InventoryError::Conflict)
    ));

    let db = &fixture.inventory.store.database;
    sqlx::query(
        "CREATE TRIGGER reject_pin_audit BEFORE INSERT ON audit_events
         WHEN NEW.action = 'device.pin_approved' BEGIN SELECT RAISE(ABORT, 'test'); END",
    )
    .execute(db)
    .await
    .unwrap();
    assert!(
        fixture
            .inventory
            .approve_poll_pin(&admin, id, &pin)
            .await
            .is_err()
    );
    let pending: bool = sqlx::query_scalar(
        "SELECT pinned_fingerprint IS NULL AND pending_fingerprint = ?
         AND pin_approved_by IS NULL FROM devices WHERE id = ?",
    )
    .bind(pin.as_slice())
    .bind(id)
    .fetch_one(db)
    .await
    .unwrap();
    assert!(pending);

    sqlx::query("DROP TRIGGER reject_pin_audit")
        .execute(db)
        .await
        .unwrap();
    fixture
        .inventory
        .approve_poll_pin(&admin, id, &pin)
        .await
        .unwrap();
    let approved: (Vec<u8>, String, String) = sqlx::query_as(
        "SELECT pinned_fingerprint, pin_approved_by, actor FROM devices
         JOIN audit_events ON target = CAST(devices.id AS TEXT)
         WHERE action = 'device.pin_approved' ORDER BY audit_events.id DESC LIMIT 1",
    )
    .fetch_one(db)
    .await
    .unwrap();
    assert_eq!(
        approved,
        (pin.to_vec(), "test-admin".into(), "test-admin".into())
    );
}

#[tokio::test]
async fn readback_requires_the_job_key_and_current_device_result() {
    let root = tempfile::tempdir().unwrap();
    let fixture = Fixture::new(&root).await;
    let (lease, now) = fixture.claim(0).await;
    let id = fixture.fence.device_id;
    let key = format!("poll:{id}:0:{}:0", now.utc_ms.div_euclid(90_000));
    let db = &fixture.inventory.store.database;
    sqlx::raw_sql(
        "CREATE TABLE commit_check (
             site_id INTEGER REFERENCES sites(id) DEFERRABLE INITIALLY DEFERRED
         );
         CREATE TRIGGER reject_result_commit AFTER UPDATE OF last_poll_operation_key ON devices
         BEGIN INSERT INTO commit_check VALUES (-1); END;",
    )
    .execute(db)
    .await
    .unwrap();
    let outcome = fixture
        .inventory
        .record_poll_status(
            &fixture.queue,
            &lease,
            &fixture.fence,
            fixture.at(10),
            &PollResult::Failed(ReadError::Transport),
            || now,
        )
        .await;
    assert!(matches!(
        outcome,
        Err(ObservationError::UnconfirmedCommit { operation_key, .. }) if operation_key == key
    ));
    let readback = |id, key| fixture.inventory.read_poll_commit::<TestAudit>(id, key);
    assert_eq!(readback(id, &key).await.unwrap(), None);
    sqlx::query("DROP TRIGGER reject_result_commit")
        .execute(db)
        .await
        .unwrap();
    assert!(
        fixture
            .record(
                &lease,
                now,
                fixture.at(10),
                PollResult::Failed(ReadError::Transport)
            )
            .await
    );
    assert_eq!(
        readback(id, &key).await.unwrap(),
        Some(PollCommit {
            applied: true,
            verified: false
        }),
    );
    assert_eq!(readback(id + 1, &key).await.unwrap(), None);
    assert_eq!(readback(id, "different-key").await.unwrap(), None);
}

#[tokio::test]
async fn expired_claim_cannot_record_status() {
    let root = tempfile::tempdir().unwrap();
    let fixture = Fixture::new(&root).await;
    let (lease, mut now) = fixture.claim(0).await;
    now.monotonic += Duration::from_secs(10);
    assert!(
        !fixture
            .record(
                &lease,
                now,
                fixture.at(1),
                PollResult::TrustPending([1; 32])
            )
            .await
    );
}
