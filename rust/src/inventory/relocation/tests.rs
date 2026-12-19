use std::net::IpAddr;

use tempfile::TempDir;
use zeroize::Zeroizing;

use super::*;
use crate::{
    auth::InventoryActor,
    bootstrap::inventory::{Change, DeviceInput, Role, tests::inventory},
};

struct Fixture {
    _root: TempDir,
    inventory: Inventory,
    ap_old: i64,
    ap_new: i64,
    cpe_one: i64,
    cpe_two: i64,
    site: i64,
}

impl Fixture {
    async fn new() -> Self {
        let root = tempfile::tempdir().unwrap();
        let (inventory, actor, site) = inventory(&root).await;
        let ap_old = save_device(&inventory, &actor, site, "192.0.2.1", Role::Ap, None).await;
        let ap_new = save_device(&inventory, &actor, site, "192.0.2.2", Role::Ap, None).await;
        let cpe_one = save_device(
            &inventory,
            &actor,
            site,
            "192.0.2.10",
            Role::Cpe,
            Some(ap_old),
        )
        .await;
        let cpe_two = save_device(
            &inventory,
            &actor,
            site,
            "192.0.2.11",
            Role::Cpe,
            Some(ap_old),
        )
        .await;
        sqlx::query(
            "UPDATE devices SET model = 'TNA-303X', verified_serial = CASE id
                 WHEN ? THEN 'fixture-serial-one' ELSE 'fixture-serial-two' END,
                 pinned_fingerprint = zeroblob(32) WHERE id IN (?, ?)",
        )
        .bind(cpe_one)
        .bind(cpe_one)
        .bind(cpe_two)
        .execute(&inventory.store.database)
        .await
        .unwrap();
        for (id, mac) in [
            (cpe_one, "02:00:00:00:00:01"),
            (cpe_two, "02:00:00:00:00:02"),
        ] {
            sqlx::query("INSERT INTO device_radio_macs (device_id, mac) VALUES (?, ?)")
                .bind(id)
                .bind(mac)
                .execute(&inventory.store.database)
                .await
                .unwrap();
        }
        Self {
            _root: root,
            inventory,
            ap_old,
            ap_new,
            cpe_one,
            cpe_two,
            site,
        }
    }

    fn ap_fence(&self) -> PollFence<'_> {
        PollFence {
            device_id: self.ap_new,
            revision: 0,
            site_id: self.site,
            ip: "192.0.2.2",
            secret_version: 1,
        }
    }

    fn cpe_fence(&self, id: i64, ip: &'static str) -> PollFence<'_> {
        PollFence {
            device_id: id,
            revision: 0,
            site_id: self.site,
            ip,
            secret_version: 1,
        }
    }
}

async fn save_device(
    inventory: &Inventory,
    actor: &InventoryActor,
    site: i64,
    ip: &str,
    role: Role,
    parent_device_id: Option<i64>,
) -> i64 {
    inventory
        .change(
            actor,
            Change::SaveDevice(
                None,
                DeviceInput {
                    ip: ip.parse::<IpAddr>().unwrap(),
                    site_id: Some(site),
                    vendor: Some("tachyon".into()),
                    model: Some("TNA-301".into()),
                    role: Some(role),
                    parent_device_id,
                    username: Some(Zeroizing::new("fake-user".into())),
                    password: Some(Zeroizing::new("fake-password".into())),
                    approved_fingerprint: None,
                    approved_endpoint: None,
                },
            ),
        )
        .await
        .unwrap()
}

#[tokio::test]
async fn confirmed_move_updates_the_same_cpe_address_and_ap() {
    let fixture = Fixture::new().await;
    let moved = fixture
        .inventory
        .commit_cpe_move(
            &fixture.ap_fence(),
            &fixture.cpe_fence(fixture.cpe_one, "192.0.2.10"),
            "fixture-serial-one",
            "02:00:00:00:00:01",
            "192.0.2.41".parse().unwrap(),
            1_800_000_000,
        )
        .await
        .unwrap();
    assert!(moved);
    let location: (String, Option<i64>) =
        sqlx::query_as("SELECT ip, parent_device_id FROM devices WHERE id = ?")
            .bind(fixture.cpe_one)
            .fetch_one(&fixture.inventory.store.database)
            .await
            .unwrap();
    assert_eq!(location, ("192.0.2.41".into(), Some(fixture.ap_new)));
    let count: i64 = sqlx::query_scalar("SELECT count(*) FROM devices WHERE id = ?")
        .bind(fixture.cpe_one)
        .fetch_one(&fixture.inventory.store.database)
        .await
        .unwrap();
    assert_eq!(count, 1);
    assert_ne!(fixture.ap_old, fixture.ap_new);
}

#[tokio::test]
async fn another_device_owning_the_destination_blocks_all_relocation_writes() {
    let fixture = Fixture::new().await;
    let actor = InventoryActor::admin_for_test();
    let owner = save_device(
        &fixture.inventory,
        &actor,
        fixture.site,
        "192.0.2.41",
        Role::Ap,
        None,
    )
    .await;
    let before: Vec<(i64, String, Option<i64>)> = sqlx::query_as(
        "SELECT id, ip, parent_device_id FROM devices WHERE id IN (?, ?) ORDER BY id",
    )
    .bind(fixture.cpe_one)
    .bind(owner)
    .fetch_all(&fixture.inventory.store.database)
    .await
    .unwrap();
    let moved = fixture
        .inventory
        .commit_cpe_move(
            &fixture.ap_fence(),
            &fixture.cpe_fence(fixture.cpe_one, "192.0.2.10"),
            "fixture-serial-one",
            "02:00:00:00:00:01",
            "192.0.2.41".parse().unwrap(),
            1_800_000_000,
        )
        .await
        .unwrap();
    let after: Vec<(i64, String, Option<i64>)> = sqlx::query_as(
        "SELECT id, ip, parent_device_id FROM devices WHERE id IN (?, ?) ORDER BY id",
    )
    .bind(fixture.cpe_one)
    .bind(owner)
    .fetch_all(&fixture.inventory.store.database)
    .await
    .unwrap();
    let writes: i64 = sqlx::query_scalar("SELECT count(*) FROM config_write_attempts")
        .fetch_one(&fixture.inventory.store.database)
        .await
        .unwrap();
    assert!(!moved);
    assert_eq!(after, before);
    assert_eq!(writes, 0);
}

#[tokio::test]
async fn missing_or_ambiguous_identity_defers_only_that_cpe() {
    let fixture = Fixture::new().await;
    sqlx::query("INSERT INTO device_radio_macs (device_id, mac) VALUES (?, ?)")
        .bind(fixture.cpe_two)
        .bind("02:00:00:00:00:01")
        .execute(&fixture.inventory.store.database)
        .await
        .unwrap();
    let ambiguous = fixture
        .inventory
        .commit_cpe_move(
            &fixture.ap_fence(),
            &fixture.cpe_fence(fixture.cpe_one, "192.0.2.10"),
            "fixture-serial-one",
            "02:00:00:00:00:01",
            "192.0.2.41".parse().unwrap(),
            1_800_000_000,
        )
        .await
        .unwrap();
    let mismatched_serial = fixture
        .inventory
        .commit_cpe_move(
            &fixture.ap_fence(),
            &fixture.cpe_fence(fixture.cpe_two, "192.0.2.11"),
            "different-serial",
            "02:00:00:00:00:02",
            "192.0.2.43".parse().unwrap(),
            1_800_000_000,
        )
        .await
        .unwrap();
    let missing = fixture
        .inventory
        .cpe_candidates_by_radio_mac("02:00:00:00:00:03")
        .await
        .unwrap();
    let valid = fixture
        .inventory
        .commit_cpe_move(
            &fixture.ap_fence(),
            &fixture.cpe_fence(fixture.cpe_two, "192.0.2.11"),
            "fixture-serial-two",
            "02:00:00:00:00:02",
            "192.0.2.42".parse().unwrap(),
            1_800_000_000,
        )
        .await
        .unwrap();
    let locations: Vec<(i64, String)> =
        sqlx::query_as("SELECT id, ip FROM devices WHERE id IN (?, ?) ORDER BY id")
            .bind(fixture.cpe_one)
            .bind(fixture.cpe_two)
            .fetch_all(&fixture.inventory.store.database)
            .await
            .unwrap();
    assert!(!ambiguous);
    assert!(!mismatched_serial);
    assert!(missing.is_empty());
    assert!(valid);
    assert_eq!(
        locations,
        [
            (fixture.cpe_one, "192.0.2.10".into()),
            (fixture.cpe_two, "192.0.2.42".into())
        ]
    );
}

async fn prepare_ap_move(fixture: &Fixture) {
    mark_ap_missing(fixture, fixture.ap_new).await;
    sqlx::query("UPDATE devices SET parent_device_id = ? WHERE id = ?")
        .bind(fixture.ap_new)
        .bind(fixture.cpe_one)
        .execute(&fixture.inventory.store.database)
        .await
        .unwrap();
}

async fn ap_move(fixture: &Fixture) -> bool {
    fixture
        .inventory
        .commit_ap_move(
            &fixture.ap_fence(),
            fixture.cpe_one,
            "AP-SER-1",
            "192.0.2.99".parse().unwrap(),
            1_800_000_000,
        )
        .await
        .unwrap()
}

async fn mark_ap_missing(fixture: &Fixture, ap_id: i64) {
    sqlx::query(
        "UPDATE devices SET verified_serial = 'AP-SER-1', pinned_fingerprint = zeroblob(32),
             measured_status = 'offline', last_error = 'deadline' WHERE id = ?",
    )
    .bind(ap_id)
    .execute(&fixture.inventory.store.database)
    .await
    .unwrap();
}

#[tokio::test]
async fn missing_parent_ap_requires_pin_serial_and_unhealthy_status() {
    let fixture = Fixture::new().await;
    assert!(
        fixture
            .inventory
            .missing_parent_ap(fixture.ap_new)
            .await
            .unwrap()
            .is_none()
    );
    mark_ap_missing(&fixture, fixture.ap_new).await;
    let ap = fixture
        .inventory
        .missing_parent_ap(fixture.ap_new)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(ap.id, fixture.ap_new);
    assert_eq!(ap.ip, "192.0.2.2");
    assert!(ap.pinned_fingerprint.is_some());
    assert_eq!(ap.verified_serial.as_deref(), Some("AP-SER-1"));
    sqlx::query("UPDATE devices SET measured_status = 'online', last_error = NULL WHERE id = ?")
        .bind(fixture.ap_new)
        .execute(&fixture.inventory.store.database)
        .await
        .unwrap();
    assert!(
        fixture
            .inventory
            .missing_parent_ap(fixture.ap_new)
            .await
            .unwrap()
            .is_none()
    );
}

#[tokio::test]
async fn commit_ap_move_relocates_missing_ap_and_records_audit() {
    let fixture = Fixture::new().await;
    prepare_ap_move(&fixture).await;
    let moved = fixture
        .inventory
        .commit_ap_move(
            &fixture.ap_fence(),
            fixture.cpe_one,
            "AP-SER-1",
            "192.0.2.99".parse().unwrap(),
            1_800_000_000,
        )
        .await
        .unwrap();
    assert!(moved);
    let row: (String, Option<String>, Option<String>, i64, i64) = sqlx::query_as(
        "SELECT ip, measured_status, last_error, next_poll_at, poll_revision
         FROM devices WHERE id = ?",
    )
    .bind(fixture.ap_new)
    .fetch_one(&fixture.inventory.store.database)
    .await
    .unwrap();
    assert_eq!(
        row,
        ("192.0.2.99".into(), Some("online".into()), None, 0, 1)
    );
    let audit: (String, String) =
        sqlx::query_as("SELECT actor, target FROM audit_events WHERE action = 'ap.relocated'")
            .fetch_one(&fixture.inventory.store.database)
            .await
            .unwrap();
    assert_eq!(
        audit,
        (
            format!("cpe-peer:{}", fixture.cpe_one),
            format!("ap:{}:192.0.2.2->192.0.2.99", fixture.ap_new)
        )
    );
}

#[tokio::test]
async fn commit_ap_move_rejects_wrong_serial_and_taken_destination() {
    let fixture = Fixture::new().await;
    prepare_ap_move(&fixture).await;
    let wrong_serial = fixture
        .inventory
        .commit_ap_move(
            &fixture.ap_fence(),
            fixture.cpe_one,
            "WRONG-SERIAL",
            "192.0.2.99".parse().unwrap(),
            1_800_000_000,
        )
        .await
        .unwrap();
    let taken = fixture
        .inventory
        .commit_ap_move(
            &fixture.ap_fence(),
            fixture.cpe_one,
            "AP-SER-1",
            "192.0.2.1".parse().unwrap(),
            1_800_000_000,
        )
        .await
        .unwrap();
    let same_ip = fixture
        .inventory
        .commit_ap_move(
            &fixture.ap_fence(),
            fixture.cpe_one,
            "AP-SER-1",
            "192.0.2.2".parse().unwrap(),
            1_800_000_000,
        )
        .await
        .unwrap();
    let ip: String = sqlx::query_scalar("SELECT ip FROM devices WHERE id = ?")
        .bind(fixture.ap_new)
        .fetch_one(&fixture.inventory.store.database)
        .await
        .unwrap();
    let audits: i64 =
        sqlx::query_scalar("SELECT count(*) FROM audit_events WHERE action = 'ap.relocated'")
            .fetch_one(&fixture.inventory.store.database)
            .await
            .unwrap();
    assert!(!wrong_serial);
    assert!(!taken);
    assert!(!same_ip);
    assert_eq!(ip, "192.0.2.2");
    assert_eq!(audits, 0);
}

#[tokio::test]
async fn commit_ap_move_rejects_stale_poll_revision() {
    let fixture = Fixture::new().await;
    prepare_ap_move(&fixture).await;
    let stale = PollFence {
        revision: 99,
        ..fixture.ap_fence()
    };
    let moved = fixture
        .inventory
        .commit_ap_move(
            &stale,
            fixture.cpe_one,
            "AP-SER-1",
            "192.0.2.99".parse().unwrap(),
            1_800_000_000,
        )
        .await
        .unwrap();
    assert!(!moved);
}

#[tokio::test]
async fn commit_ap_move_rejects_concurrent_ap_recovery() {
    let fixture = Fixture::new().await;
    prepare_ap_move(&fixture).await;
    sqlx::query("UPDATE devices SET measured_status = 'online', last_error = NULL WHERE id = ?")
        .bind(fixture.ap_new)
        .execute(&fixture.inventory.store.database)
        .await
        .unwrap();
    assert!(!ap_move(&fixture).await);
}

#[tokio::test]
async fn commit_ap_move_rejects_pending_fingerprint() {
    let fixture = Fixture::new().await;
    prepare_ap_move(&fixture).await;
    sqlx::query("UPDATE devices SET pending_fingerprint = zeroblob(32) WHERE id = ?")
        .bind(fixture.ap_new)
        .execute(&fixture.inventory.store.database)
        .await
        .unwrap();
    assert!(!ap_move(&fixture).await);
}

#[tokio::test]
async fn commit_ap_move_rejects_cpe_no_longer_parented_to_ap() {
    let fixture = Fixture::new().await;
    prepare_ap_move(&fixture).await;
    sqlx::query("UPDATE devices SET parent_device_id = ? WHERE id = ?")
        .bind(fixture.ap_old)
        .bind(fixture.cpe_one)
        .execute(&fixture.inventory.store.database)
        .await
        .unwrap();
    assert!(!ap_move(&fixture).await);
}

#[tokio::test]
async fn missing_parent_ap_ignores_empty_verified_serial() {
    let fixture = Fixture::new().await;
    prepare_ap_move(&fixture).await;
    sqlx::query("UPDATE devices SET verified_serial = '' WHERE id = ?")
        .bind(fixture.ap_new)
        .execute(&fixture.inventory.store.database)
        .await
        .unwrap();
    assert!(
        fixture
            .inventory
            .missing_parent_ap(fixture.ap_new)
            .await
            .unwrap()
            .is_none()
    );
    assert!(
        !fixture
            .inventory
            .commit_ap_move(
                &fixture.ap_fence(),
                fixture.cpe_one,
                "",
                "192.0.2.99".parse().unwrap(),
                1_800_000_000,
            )
            .await
            .unwrap()
    );
}

#[tokio::test]
async fn relocation_keeps_an_explicit_cpe_site_when_the_parent_changes() {
    let fixture = Fixture::new().await;
    let pool = &fixture.inventory.store.database;
    let separate: i64 =
        sqlx::query_scalar("INSERT INTO sites (name) VALUES ('Separate') RETURNING id")
            .fetch_one(pool)
            .await
            .unwrap();
    sqlx::query("UPDATE devices SET site_id = ? WHERE id = ?")
        .bind(separate)
        .bind(fixture.cpe_one)
        .execute(pool)
        .await
        .unwrap();
    let mut cpe = fixture.cpe_fence(fixture.cpe_one, "192.0.2.10");
    cpe.site_id = separate;
    assert!(
        fixture
            .inventory
            .commit_cpe_move(
                &fixture.ap_fence(),
                &cpe,
                "fixture-serial-one",
                "02:00:00:00:00:01",
                "192.0.2.41".parse().unwrap(),
                1_800_000_000,
            )
            .await
            .unwrap()
    );
    let saved: (i64, i64, String) =
        sqlx::query_as("SELECT site_id, parent_device_id, ip FROM devices WHERE id = ?")
            .bind(fixture.cpe_one)
            .fetch_one(pool)
            .await
            .unwrap();
    assert_eq!(saved, (separate, fixture.ap_new, "192.0.2.41".into()));
}
