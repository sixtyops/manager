use sqlx::{SqlitePool, sqlite::SqliteConnectOptions};
use tempfile::TempDir;

use super::*;
use crate::auth::Admin;

pub(super) async fn inventory(root: &TempDir) -> (Inventory, InventoryActor, i64) {
    let database = SqlitePool::connect_with(
        SqliteConnectOptions::new()
            .filename(root.path().join("manager.db"))
            .create_if_missing(true),
    )
    .await
    .unwrap();
    sqlx::migrate!().run(&database).await.unwrap();
    let store = SecretStore::open(
        database,
        root.path().join("keys"),
        root.path().join("backups"),
    )
    .await
    .unwrap();
    let key = store.setup(false).await.unwrap();
    store.verify(&key, &Admin::for_test()).await.unwrap();

    let inventory = Inventory::new(store, watch::channel(()).0);
    let actor = InventoryActor::for_test();
    let site = SiteFields {
        name: Some("Test site".into()),
        location: None,
        latitude: None,
        longitude: None,
    };
    let site_id = inventory
        .change(&actor, Change::SaveSite(None, site))
        .await
        .unwrap();
    (inventory, actor, site_id)
}

pub(super) fn device(site_id: i64) -> DeviceInput {
    DeviceInput {
        ip: IpAddr::from([192, 0, 2, 31]),
        site_id: Some(site_id),
        vendor: Some("tachyon".into()),
        model: Some("test".into()),
        role: Some(Role::Ap),
        parent_device_id: None,
        username: Some(Zeroizing::new("synthetic-user".into())),
        password: Some(Zeroizing::new("synthetic-password".into())),
    }
}

#[tokio::test]
async fn device_changes_commit_one_audit_event_each() {
    let root = tempfile::tempdir().unwrap();
    let (inventory, actor, site_id) = inventory(&root).await;
    let database = &inventory.store.database;
    let id = inventory
        .change(&actor, Change::SaveDevice(None, device(site_id)))
        .await
        .unwrap();

    let mut edit = device(site_id);
    edit.ip = IpAddr::from([192, 0, 2, 32]);
    edit.username = None;
    edit.password = None;
    inventory
        .change(&actor, Change::SaveDevice(Some(id), edit))
        .await
        .unwrap();

    let version: i64 = sqlx::query_scalar(
        "SELECT s.version FROM devices d JOIN secret_versions s
         ON s.secret_id = d.secret_id AND s.version = d.secret_version WHERE d.id = ?",
    )
    .bind(id)
    .fetch_one(database)
    .await
    .unwrap();
    assert_eq!(version, 1);
    let version_count: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM secret_versions")
        .fetch_one(database)
        .await
        .unwrap();
    assert_eq!(version_count, 1);

    for _ in 0..2 {
        inventory
            .change(&actor, Change::DeleteDevice(id))
            .await
            .unwrap();
    }
    let audit: Vec<(String, String, String)> = sqlx::query_as(
        "SELECT actor, action, target FROM audit_events WHERE action LIKE 'device.%' ORDER BY id",
    )
    .fetch_all(database)
    .await
    .unwrap();
    let expected = ["device.created", "device.updated", "device.deleted"]
        .map(|action| ("test-operator".into(), action.into(), id.to_string()));
    assert_eq!(audit, expected);
    database.close().await;
}

fn minimal_device(ip: [u8; 4]) -> DeviceInput {
    DeviceInput {
        ip: IpAddr::from(ip),
        site_id: None,
        vendor: None,
        model: None,
        role: None,
        parent_device_id: None,
        username: Some(Zeroizing::new("synthetic-user".into())),
        password: Some(Zeroizing::new("synthetic-password".into())),
    }
}

async fn apply_location(inventory: &Inventory, device_id: i64, location: &str) {
    let mut tx = inventory
        .store
        .database
        .begin_with("BEGIN IMMEDIATE")
        .await
        .unwrap();
    crate::snapshots::apply_snmp_location(
        &mut tx,
        device_id,
        "tachyon",
        &serde_json::json!({"services": {"snmp": {"location": location}}}),
    )
    .await
    .unwrap();
    tx.commit().await.unwrap();
}

#[tokio::test]
async fn three_field_create_assigns_unassigned_site_with_discovery_placeholders() {
    let root = tempfile::tempdir().unwrap();
    let (inventory, actor, _site_id) = inventory(&root).await;
    let database = &inventory.store.database;
    let first = inventory
        .change(
            &actor,
            Change::SaveDevice(None, minimal_device([192, 0, 2, 41])),
        )
        .await
        .unwrap();
    let second = inventory
        .change(
            &actor,
            Change::SaveDevice(None, minimal_device([192, 0, 2, 42])),
        )
        .await
        .unwrap();

    let rows: Vec<(String, String, String, String)> = sqlx::query_as(
        "SELECT d.vendor, d.model, d.role, s.name FROM devices d
         JOIN sites s ON s.id = d.site_id ORDER BY d.id",
    )
    .fetch_all(database)
    .await
    .unwrap();
    assert_eq!(
        rows,
        [
            (
                "unknown".into(),
                "unknown".into(),
                "ap".into(),
                "Unassigned".into()
            ),
            (
                "unknown".into(),
                "unknown".into(),
                "ap".into(),
                "Unassigned".into()
            )
        ]
    );
    let unassigned: i64 =
        sqlx::query_scalar("SELECT COUNT(*) FROM sites WHERE name = 'Unassigned'")
            .fetch_one(database)
            .await
            .unwrap();
    assert_eq!(unassigned, 1);
    assert_ne!(first, second);
    database.close().await;
}

#[tokio::test]
async fn snmp_location_syncs_unassigned_device_and_flags_explicit_site_mismatch() {
    let root = tempfile::tempdir().unwrap();
    let (inventory, actor, site_id) = inventory(&root).await;
    let database = &inventory.store.database;
    let unassigned = inventory
        .change(
            &actor,
            Change::SaveDevice(None, minimal_device([192, 0, 2, 43])),
        )
        .await
        .unwrap();

    apply_location(&inventory, unassigned, "  Radio Tower TX ").await;
    let synced: (String, Option<String>) = sqlx::query_as(
        "SELECT s.name, d.observed_snmp_location FROM devices d
         JOIN sites s ON s.id = d.site_id WHERE d.id = ?",
    )
    .bind(unassigned)
    .fetch_one(database)
    .await
    .unwrap();
    assert_eq!(
        synced,
        ("Radio Tower TX".into(), Some("Radio Tower TX".into()))
    );

    let second = inventory
        .change(
            &actor,
            Change::SaveDevice(None, minimal_device([192, 0, 2, 44])),
        )
        .await
        .unwrap();
    apply_location(&inventory, second, "RADIO TOWER TX").await;
    let matches: i64 =
        sqlx::query_scalar("SELECT COUNT(*) FROM sites WHERE lower(trim(name)) = 'radio tower tx'")
            .fetch_one(database)
            .await
            .unwrap();
    assert_eq!(matches, 1);

    let explicit = inventory
        .change(&actor, Change::SaveDevice(None, device(site_id)))
        .await
        .unwrap();
    apply_location(&inventory, explicit, "Radio Tower TX").await;
    let kept: (i64, Option<String>) =
        sqlx::query_as("SELECT site_id, observed_snmp_location FROM devices WHERE id = ?")
            .bind(explicit)
            .fetch_one(database)
            .await
            .unwrap();
    assert_eq!(kept, (site_id, Some("Radio Tower TX".into())));

    let topology = inventory.topology().await.unwrap();
    assert_eq!(
        topology.devices[&explicit].observed_snmp_location,
        Some("Radio Tower TX".into())
    );
    assert!(topology.devices[&explicit].snmp_location_mismatch);
    assert!(!topology.devices[&unassigned].snmp_location_mismatch);
    let listed = inventory.devices("ap", None, 100, 0).await.unwrap();
    let listed_explicit = listed.iter().find(|d| d.id == explicit).unwrap();
    assert!(listed_explicit.snmp_location_mismatch);
    database.close().await;
}

#[test]
fn device_input_accepts_three_field_and_explicit_bodies() {
    let minimal: DeviceInput = serde_json::from_value(serde_json::json!({
        "ip": "192.0.2.60", "username": "operator-user", "password": "operator-password"
    }))
    .unwrap();
    assert!(minimal.site_id.is_none());
    assert!(minimal.vendor.is_none());
    assert!(minimal.model.is_none());
    assert!(minimal.role.is_none());

    let explicit: DeviceInput = serde_json::from_value(serde_json::json!({
        "ip": "192.0.2.61", "site_id": 7, "vendor": "tachyon", "model": "TNA-301",
        "role": "ap", "username": "operator-user", "password": "operator-password"
    }))
    .unwrap();
    assert_eq!(explicit.site_id, Some(7));
    assert_eq!(explicit.vendor.as_deref(), Some("tachyon"));
    assert_eq!(explicit.model.as_deref(), Some("TNA-301"));
    assert!(explicit.role == Some(Role::Ap));
}

#[tokio::test]
async fn failed_create_audit_rolls_back_device_and_secret_version() {
    let root = tempfile::tempdir().unwrap();
    let (inventory, actor, site_id) = inventory(&root).await;
    let database = &inventory.store.database;
    sqlx::query(
        "CREATE TRIGGER fail_inventory_audit BEFORE INSERT ON audit_events
         WHEN NEW.action = 'device.created'
         BEGIN SELECT RAISE(ABORT, 'test audit failure'); END",
    )
    .execute(database)
    .await
    .unwrap();

    let result = inventory
        .change(&actor, Change::SaveDevice(None, device(site_id)))
        .await;
    assert!(matches!(result, Err(InventoryError::Audit(_))));

    let counts: (i64, i64, i64) = sqlx::query_as(
        "SELECT (SELECT COUNT(*) FROM devices),
                (SELECT COUNT(*) FROM secret_versions),
                (SELECT COUNT(*) FROM audit_events WHERE action LIKE 'device.%')",
    )
    .fetch_one(database)
    .await
    .unwrap();
    assert_eq!(counts, (0, 0, 0));
    database.close().await;
}

#[tokio::test]
async fn status_keeps_last_success_and_becomes_unknown_when_stale() {
    use super::status::Status;

    let root = tempfile::tempdir().unwrap();
    let (inventory, actor, site_id) = inventory(&root).await;
    let id = inventory
        .change(&actor, Change::SaveDevice(None, device(site_id)))
        .await
        .unwrap();
    let now: i64 = sqlx::query_scalar("SELECT unixepoch()")
        .fetch_one(&inventory.store.database)
        .await
        .unwrap();

    let initial = inventory.topology().await.unwrap();
    assert_eq!(initial.devices[&id].status, Status::Unknown);
    assert_eq!(initial.devices[&id].last_seen_at, None);

    inventory.record_status(id, true, now - 181).await.unwrap();
    let stale = inventory.topology().await.unwrap();
    assert_eq!(stale.devices[&id].status, Status::Unknown);
    assert_eq!(stale.devices[&id].last_seen_at, Some(now - 181));

    inventory.record_status(id, true, now - 2).await.unwrap();
    let online = inventory.topology().await.unwrap();
    assert_eq!(online.devices[&id].status, Status::Online);

    inventory.record_status(id, false, now - 1).await.unwrap();
    inventory.record_status(id, true, now - 2).await.unwrap();
    let offline = inventory.topology().await.unwrap();
    assert_eq!(offline.devices[&id].status, Status::Offline);
    assert_eq!(offline.devices[&id].last_seen_at, Some(now - 2));
}
