use std::{
    net::IpAddr,
    time::{Duration, Instant},
};

use sqlx::SqliteConnection;
use tempfile::TempDir;

use super::*;
use crate::{
    bootstrap::inventory::{
        Change, DeviceInput,
        tests::{device as inventory_device, inventory},
    },
    queue::{ClaimEvent, LeaseRequest},
};

#[test]
fn verified_poll_is_due_88_seconds_after_observation() {
    assert_eq!(verified_poll_due_at(1_000), 1_088);
}

#[test]
fn device_text_accepts_255_unicode_chars_and_rejects_ascii_controls() {
    assert!(valid_device_text(&"é".repeat(255)));
    assert!(!valid_device_text(&"é".repeat(256)));
    assert!(!valid_device_text("radio\nserial"));
    assert!(!valid_device_text("radio\u{7f}"));
}

fn device(site_id: i64) -> DeviceInput {
    DeviceInput {
        model: Some("tna-301".into()),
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
        Self::with_input(root, device).await
    }

    async fn with_input(root: &TempDir, input: impl FnOnce(i64) -> DeviceInput) -> Self {
        let (inventory, actor, site_id) = inventory(root).await;
        let id = inventory
            .change(&actor, Change::SaveDevice(None, input(site_id)))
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
            .approve_poll_pin(&Admin::for_test(), self.fence.device_id, pin, None)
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
    PollResult::Verified {
        identity: Identity {
            model: "TNA-301".into(),
            role: read_contract::Role::Ap,
            serial: serial.into(),
            firmware: "3.5".into(),
            interface_macs: Vec::new(),
            peers: None,
        },
        discovered: None,
    }
}

fn discovered_proof() -> PollResult {
    PollResult::Verified {
        identity: Identity {
            model: "TNA-301".into(),
            role: read_contract::Role::Ap,
            serial: "discovered-serial".into(),
            firmware: "3.5".into(),
            interface_macs: Vec::new(),
            peers: None,
        },
        discovered: Some(crate::read_contract::DiscoveredIdentity {
            vendor: "tachyon".into(),
            model: "TNA-301".into(),
            role: read_contract::Role::Ap,
        }),
    }
}

#[tokio::test]
async fn pending_ssh_and_key_rotation_preserve_the_transport() {
    let root = tempfile::tempdir().unwrap();
    let mut fixture = Fixture::with_input(&root, |site_id| DeviceInput {
        vendor: None,
        model: None,
        role: None,
        ..inventory_device(site_id)
    })
    .await;
    let id = fixture.fence.device_id;
    let (lease, now) = fixture.claim(0).await;
    assert!(
        fixture
            .record(
                &lease,
                now,
                fixture.at(10),
                PollResult::SshTrustPending([1; 32])
            )
            .await
    );
    let endpoint = Endpoint {
        ip: [192, 0, 2, 31].into(),
        pin_transport: Transport::Ssh,
        port: 22,
    };
    fixture
        .inventory
        .approve_poll_pin(&Admin::for_test(), id, &[1; 32], Some(endpoint))
        .await
        .unwrap();
    fixture.fence.revision += 1;
    let (lease, now) = fixture.claim(1).await;
    assert!(
        fixture
            .record(
                &lease,
                now,
                fixture.at(1),
                PollResult::CertificateChanged(Some([2; 32]))
            )
            .await
    );
    let topology = fixture.inventory.topology().await.unwrap();
    let row = &topology.devices[&id];
    assert_eq!(row.pin_transport, Transport::Ssh);
    assert_eq!(row.role, Role::Router);
    assert_eq!(row.pending_fingerprint, Some("02".repeat(32)));
    assert!(!row.pinned);
    let admin = Admin::for_test();
    assert!(
        fixture
            .inventory
            .approve_poll_pin(&admin, id, &[1; 32], Some(endpoint))
            .await
            .is_err()
    );
    fixture
        .inventory
        .approve_poll_pin(&admin, id, &[2; 32], Some(endpoint))
        .await
        .unwrap();
}

#[tokio::test]
async fn three_field_device_polls_discovers_and_syncs_site() {
    let root = tempfile::tempdir().unwrap();
    let (inventory, actor, _site_id) = inventory(&root).await;
    let input = DeviceInput {
        ip: std::net::IpAddr::from([192, 0, 2, 77]),
        site_id: None,
        vendor: None,
        model: None,
        role: None,
        parent_device_id: None,
        username: Some(zeroize::Zeroizing::new("synthetic-user".into())),
        password: Some(zeroize::Zeroizing::new("synthetic-password".into())),
        approved_fingerprint: None,
        approved_endpoint: None,
    };
    let id = inventory
        .change(&actor, Change::SaveDevice(None, input))
        .await
        .unwrap();
    let db = &inventory.store.database;
    let placeholders: (String, String, String) =
        sqlx::query_as("SELECT vendor, model, role FROM devices WHERE id = ?")
            .bind(id)
            .fetch_one(db)
            .await
            .unwrap();
    assert_eq!(
        placeholders,
        ("unknown".into(), "unknown".into(), "ap".into())
    );
    let due = inventory.due_polls(0).await.unwrap();
    assert!(due.iter().any(|(due_id, ..)| *due_id == id));
    let revision: i64 = sqlx::query_scalar("SELECT poll_revision FROM devices WHERE id = ?")
        .bind(id)
        .fetch_one(db)
        .await
        .unwrap();
    let device = inventory.poll_device(id, revision).await.unwrap();
    assert!(device.is_some());
    let device = device.unwrap();
    assert_eq!(device.vendor, "unknown");
    let now = ClockReading {
        utc_ms: jiff::Timestamp::now().as_millisecond(),
        monotonic: Instant::now(),
    };
    let queue = Queue::new(db.clone(), TestAudit, || now).await.unwrap();
    let fence = device.fence();
    let request = LeaseRequest::new("test-poll", now, now.utc_ms + 10_000).unwrap();
    let lease = queue
        .claim_poll(id, revision, &device.site_id.to_string(), &request, || now)
        .await
        .unwrap()
        .unwrap();
    let pin = [7; 32];
    let at = now.utc_ms / 1000;
    let commit = inventory
        .record_poll_status(
            &queue,
            &lease,
            &fence,
            at,
            &PollResult::TrustPending(pin),
            || now,
        )
        .await
        .unwrap();
    assert!(commit.applied && !commit.verified);
    inventory
        .approve_poll_pin(&Admin::for_test(), id, &pin, None)
        .await
        .unwrap();
    let device = inventory
        .poll_device(id, revision + 1)
        .await
        .unwrap()
        .unwrap();
    let fence = device.fence();
    let next_now = ClockReading {
        utc_ms: now.utc_ms + 180_000,
        monotonic: now.monotonic,
    };
    let request = LeaseRequest::new("test-poll", next_now, next_now.utc_ms + 10_000).unwrap();
    let lease = queue
        .claim_poll(
            id,
            revision + 1,
            &device.site_id.to_string(),
            &request,
            || next_now,
        )
        .await
        .unwrap()
        .unwrap();
    let commit = inventory
        .record_poll_status(&queue, &lease, &fence, at, &discovered_proof(), || next_now)
        .await
        .unwrap();
    assert!(commit.applied && commit.verified);
    assert_discovered_identity_saved(&inventory, id).await;
}

async fn assert_discovered_identity_saved(inventory: &Inventory, id: i64) {
    let db = &inventory.store.database;
    let saved: (String, String, String, String, String) = sqlx::query_as(
        "SELECT vendor, model, role, verified_serial, firmware_version FROM devices WHERE id = ?",
    )
    .bind(id)
    .fetch_one(db)
    .await
    .unwrap();
    assert_eq!(
        saved,
        (
            "tachyon".into(),
            "TNA-301".into(),
            "ap".into(),
            "discovered-serial".into(),
            "3.5".into()
        )
    );
    let backup_eligible: bool = sqlx::query_scalar(
        "SELECT EXISTS(SELECT 1 FROM devices JOIN secret_versions USING (secret_id)
         WHERE devices.id = ? AND vendor IN ('tachyon', 'cambium', 'ubiquiti') COLLATE NOCASE
           AND pending_fingerprint IS NULL AND pinned_fingerprint IS NOT NULL
           AND length(verified_serial) > 0 AND version = secret_version AND state = 'verified')",
    )
    .bind(id)
    .fetch_one(db)
    .await
    .unwrap();
    assert!(backup_eligible);
    let mut tx = db.begin_with("BEGIN IMMEDIATE").await.unwrap();
    crate::snapshots::apply_radio_identity(
        &mut tx,
        id,
        "tachyon",
        &serde_json::json!({"services": {"snmp": {"location": "Radio Tower TX"}}}),
    )
    .await
    .unwrap();
    tx.commit().await.unwrap();
    let site: String = sqlx::query_scalar(
        "SELECT s.name FROM devices d JOIN sites s ON s.id = d.site_id WHERE d.id = ?",
    )
    .bind(id)
    .fetch_one(db)
    .await
    .unwrap();
    assert_eq!(site, "Radio Tower TX");
    db.close().await;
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
    let cycle = now.utc_ms.div_euclid(88_000);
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
    edit.model = Some("TNA-301".into());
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
            .approve_poll_pin(&admin, id, &[3; 32], None)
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
            .approve_poll_pin(&admin, id, &pin, None)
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
        .approve_poll_pin(&admin, id, &pin, None)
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
    let key = format!("poll:{id}:0:{}:0", now.utc_ms.div_euclid(88_000));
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
async fn discovered_identity_never_overwrites_identified_device() {
    let root = tempfile::tempdir().unwrap();
    let mut fixture = Fixture::new(&root).await;
    fixture.approve_first_pin().await;
    let (lease, now) = fixture.claim(1).await;
    let conflicting = PollResult::Verified {
        identity: Identity {
            model: "TNA-301".into(),
            role: read_contract::Role::Ap,
            serial: "identified-serial".into(),
            firmware: "3.5".into(),
            interface_macs: Vec::new(),
            peers: None,
        },
        discovered: Some(crate::read_contract::DiscoveredIdentity {
            vendor: "tachyon".into(),
            model: "TNA-303X".into(),
            role: read_contract::Role::Cpe,
        }),
    };
    assert!(
        fixture
            .record(&lease, now, fixture.at(9), conflicting)
            .await
    );
    let saved: (String, String, String) =
        sqlx::query_as("SELECT vendor, model, role FROM devices WHERE id = ?")
            .bind(fixture.fence.device_id)
            .fetch_one(&fixture.inventory.store.database)
            .await
            .unwrap();
    assert_eq!(saved, ("tachyon".into(), "tna-301".into(), "ap".into()));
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

#[tokio::test]
async fn explicit_router_placeholder_polls_but_rejects_radio_identity() {
    let root = tempfile::tempdir().unwrap();
    let mut fixture = Fixture::with_input(&root, |site_id| DeviceInput {
        role: Some(serde_json::from_str(r#""router""#).unwrap()),
        vendor: None,
        model: None,
        ..device(site_id)
    })
    .await;
    let id = fixture.fence.device_id;
    let device = fixture.inventory.poll_device(id, 0).await.unwrap().unwrap();
    assert_eq!(device.expected().role, Role::Router);
    assert!(!device.is_ap());
    fixture.approve_first_pin().await;
    let (lease, now) = fixture.claim(1).await;
    let commit = fixture
        .inventory
        .record_poll_status(
            &fixture.queue,
            &lease,
            &fixture.fence,
            fixture.at(1),
            &discovered_proof(),
            || now,
        )
        .await
        .unwrap();
    assert!(commit.applied && !commit.verified);
}

#[tokio::test]
async fn router_discovery_preserves_role_without_radio_topology() {
    let role = Role::Router;
    let root = tempfile::tempdir().unwrap();
    let mut fixture = Fixture::with_input(&root, |site_id| DeviceInput {
        role: None,
        vendor: None,
        model: None,
        ..device(site_id)
    })
    .await;
    fixture.approve_first_pin().await;
    let (lease, now) = fixture.claim(1).await;
    let result = PollResult::Verified {
        identity: Identity {
            model: "test-router".into(),
            role,
            serial: "synthetic-serial".into(),
            firmware: "test".into(),
            interface_macs: vec![],
            peers: None,
        },
        discovered: Some(DiscoveredIdentity {
            vendor: "test-vendor".into(),
            model: "test-router".into(),
            role,
        }),
    };
    let commit = fixture
        .inventory
        .record_poll_status(
            &fixture.queue,
            &lease,
            &fixture.fence,
            fixture.at(1),
            &result,
            || now,
        )
        .await
        .unwrap();
    assert!(commit.verified);
    let snapshot = fixture.inventory.topology().await.unwrap().snapshot();
    assert_eq!(snapshot["total_routers"], 1);
    assert_eq!(snapshot["total_aps"], 0);
    assert_eq!(snapshot["total_cpes"], 0);
    let router = &snapshot["sites"][0]["routers"][0];
    assert_eq!(router["role"], "router");
    assert_eq!(router["model"], "test-router");
    assert!(router["parent_device_id"].is_null());
}

#[tokio::test]
async fn switch_discovery_sets_role_and_lists_the_switch() {
    let role = Role::Switch;
    let root = tempfile::tempdir().unwrap();
    let mut fixture = Fixture::with_input(&root, |site_id| DeviceInput {
        role: None,
        vendor: None,
        model: None,
        ..device(site_id)
    })
    .await;
    fixture.approve_first_pin().await;
    let (lease, now) = fixture.claim(1).await;
    let result = PollResult::Verified {
        identity: Identity {
            model: "TNS-100".into(),
            role,
            serial: "synthetic-serial".into(),
            firmware: "test".into(),
            interface_macs: vec![],
            peers: None,
        },
        discovered: Some(DiscoveredIdentity {
            vendor: "test-vendor".into(),
            model: "TNS-100".into(),
            role,
        }),
    };
    let commit = fixture
        .inventory
        .record_poll_status(
            &fixture.queue,
            &lease,
            &fixture.fence,
            fixture.at(1),
            &result,
            || now,
        )
        .await
        .unwrap();
    assert!(commit.verified);
    let snapshot = fixture.inventory.topology().await.unwrap().snapshot();
    assert_eq!(snapshot["total_switches"], 1);
    assert_eq!(snapshot["total_aps"], 0);
    assert_eq!(snapshot["total_cpes"], 0);
    let router = &snapshot["sites"][0]["switches"][0];
    assert_eq!(router["role"], "switch");
    assert_eq!(router["model"], "TNS-100");
    assert!(router["parent_device_id"].is_null());
}
