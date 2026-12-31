mod endpoint;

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
    let actor = InventoryActor::admin_for_test();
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
        approved_fingerprint: None,
        approved_endpoint: None,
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
        .map(|action| ("test-admin".into(), action.into(), id.to_string()));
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
        approved_fingerprint: None,
        approved_endpoint: None,
    }
}

async fn apply_location(inventory: &Inventory, device_id: i64, location: &str) {
    let mut tx = inventory
        .store
        .database
        .begin_with("BEGIN IMMEDIATE")
        .await
        .unwrap();
    crate::snapshots::apply_radio_identity(
        &mut tx,
        device_id,
        "tachyon",
        &serde_json::json!({"system":{"name":"ridge-ap"}, "services": {"snmp": {"location": location}}}),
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
    assert_eq!(
        topology.devices[&explicit].hostname.as_deref(),
        Some("ridge-ap")
    );
    assert!(topology.devices[&explicit].snmp_location_mismatch);
    assert!(!topology.devices[&unassigned].snmp_location_mismatch);
    let listed = inventory.devices("ap", None, 100, 0).await.unwrap();
    let listed_explicit = listed.iter().find(|d| d.id == explicit).unwrap();
    assert!(listed_explicit.snmp_location_mismatch);
    database.close().await;
}

#[tokio::test]
async fn apis_expose_pending_fingerprint_pinned_and_last_error() {
    let root = tempfile::tempdir().unwrap();
    let (inventory, actor, site_id) = inventory(&root).await;
    let database = &inventory.store.database;
    let pending = inventory
        .change(
            &actor,
            Change::SaveDevice(None, minimal_device([192, 0, 2, 71])),
        )
        .await
        .unwrap();
    sqlx::query(
        "UPDATE devices SET pending_fingerprint = zeroblob(32), last_error = 'trust_pending'
         WHERE id = ?",
    )
    .bind(pending)
    .execute(database)
    .await
    .unwrap();
    let expected_pending = "00".repeat(32);
    let aps = inventory.devices("ap", None, 100, 0).await.unwrap();
    let row = aps.iter().find(|d| d.id == pending).unwrap();
    assert_eq!(
        row.pending_fingerprint.as_deref(),
        Some(expected_pending.as_str())
    );
    assert!(!row.pinned);
    assert_eq!(row.last_error.as_deref(), Some("trust_pending"));
    let topology = inventory.topology().await.unwrap();
    let topo_row = &topology.devices[&pending];
    assert_eq!(
        topo_row.pending_fingerprint.as_deref(),
        Some(expected_pending.as_str())
    );
    assert!(!topo_row.pinned);
    assert_eq!(topo_row.last_error.as_deref(), Some("trust_pending"));
    let cpes = inventory.devices("cpe", None, 100, 0).await.unwrap();
    assert!(cpes.is_empty());
    let mut pinned_input = minimal_device([192, 0, 2, 72]);
    pinned_input.approved_fingerprint = Some("ab".repeat(32));
    let pinned_id = inventory
        .change(
            &InventoryActor::admin_for_test(),
            Change::SaveDevice(None, pinned_input),
        )
        .await
        .unwrap();
    let aps = inventory.devices("ap", None, 100, 0).await.unwrap();
    let ap = aps.iter().find(|d| d.id == pinned_id).unwrap();
    assert!(ap.pinned);
    assert_eq!(ap.pending_fingerprint, None);
    let _ = site_id;
    database.close().await;
}

#[tokio::test]
async fn approved_fingerprint_pins_atomically_on_create() {
    let root = tempfile::tempdir().unwrap();
    let (inventory, _actor, _site_id) = inventory(&root).await;
    let database = &inventory.store.database;
    let mut input = minimal_device([192, 0, 2, 73]);
    input.approved_fingerprint = Some("cd".repeat(32));
    let id = inventory
        .change(
            &InventoryActor::admin_for_test(),
            Change::SaveDevice(None, input),
        )
        .await
        .unwrap();
    let row: (bool, bool, String, i64) = sqlx::query_as(
        "SELECT pinned_fingerprint = zeroblob(0) OR length(pinned_fingerprint) = 32,
                pending_fingerprint IS NULL, pin_approved_by, next_poll_at
         FROM devices WHERE id = ?",
    )
    .bind(id)
    .fetch_one(database)
    .await
    .unwrap();
    assert!(row.0);
    assert!(row.1);
    assert_eq!(row.2, "test-admin");
    assert_eq!(row.3, 0);
    let pin: Vec<u8> = sqlx::query_scalar("SELECT pinned_fingerprint FROM devices WHERE id = ?")
        .bind(id)
        .fetch_one(database)
        .await
        .unwrap();
    assert_eq!(pin, vec![0xcd; 32]);
    let audits: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM audit_events WHERE action = 'device.pin_approved' AND target = ?",
    )
    .bind(id.to_string())
    .fetch_one(database)
    .await
    .unwrap();
    assert_eq!(audits, 1);
    database.close().await;
}

#[tokio::test]
async fn malformed_approved_fingerprint_is_rejected_without_create() {
    let root = tempfile::tempdir().unwrap();
    let (inventory, actor, _site_id) = inventory(&root).await;
    let database = &inventory.store.database;
    let mut input = minimal_device([192, 0, 2, 74]);
    input.approved_fingerprint = Some("not-hex".into());
    let result = inventory
        .change(&actor, Change::SaveDevice(None, input))
        .await;
    assert!(matches!(result, Err(InventoryError::Input)));
    let count: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM devices")
        .fetch_one(database)
        .await
        .unwrap();
    assert_eq!(count, 0);
    database.close().await;
}

#[tokio::test]
async fn operator_can_edit_metadata_but_cannot_create_delete_or_rotate_credentials() {
    let root = tempfile::tempdir().unwrap();
    let (inventory, admin, site_id) = inventory(&root).await;
    let actor = InventoryActor::for_test();
    let create = Change::SaveDevice(None, device(site_id));
    assert!(matches!(
        inventory.change(&actor, create).await,
        Err(InventoryError::Forbidden)
    ));

    let id = inventory
        .change(&admin, Change::SaveDevice(None, device(site_id)))
        .await
        .unwrap();
    assert!(matches!(
        inventory
            .change(&actor, Change::SaveDevice(Some(id), device(site_id)))
            .await,
        Err(InventoryError::Forbidden)
    ));
    assert!(matches!(
        inventory.change(&actor, Change::DeleteDevice(id)).await,
        Err(InventoryError::Forbidden)
    ));

    let mut edit = device(site_id);
    edit.model = Some("updated".into());
    edit.username = None;
    edit.password = None;
    assert_eq!(
        inventory
            .change(&actor, Change::SaveDevice(Some(id), edit))
            .await
            .unwrap(),
        id
    );

    let mut readdress = device(site_id);
    readdress.ip = [192, 0, 2, 99].into();
    readdress.username = None;
    readdress.password = None;
    assert!(matches!(
        inventory
            .change(&actor, Change::SaveDevice(Some(id), readdress))
            .await,
        Err(InventoryError::Forbidden)
    ));

    let mut metadata_target = device(site_id);
    metadata_target.ip = [169, 254, 169, 254].into();
    assert!(matches!(
        inventory
            .change(&admin, Change::SaveDevice(None, metadata_target))
            .await,
        Err(InventoryError::Input)
    ));
}

#[tokio::test]
async fn admin_with_approved_fingerprint_on_update_is_input_and_keeps_pin() {
    let root = tempfile::tempdir().unwrap();
    let (inventory, _actor, _site_id) = inventory(&root).await;
    let database = &inventory.store.database;
    let admin = InventoryActor::admin_for_test();
    let mut create = minimal_device([192, 0, 2, 76]);
    create.approved_fingerprint = Some("ab".repeat(32));
    let id = inventory
        .change(&admin, Change::SaveDevice(None, create))
        .await
        .unwrap();

    let mut edit = minimal_device([192, 0, 2, 76]);
    edit.username = None;
    edit.password = None;
    edit.approved_fingerprint = Some("cd".repeat(32));
    let result = inventory
        .change(&admin, Change::SaveDevice(Some(id), edit))
        .await;
    assert!(matches!(result, Err(InventoryError::Input)));
    let pin: Vec<u8> = sqlx::query_scalar("SELECT pinned_fingerprint FROM devices WHERE id = ?")
        .bind(id)
        .fetch_one(database)
        .await
        .unwrap();
    assert_eq!(pin, vec![0xab; 32]);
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
    assert_eq!(explicit.role, Some(Role::Ap));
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

#[tokio::test]
async fn router_parent_is_an_input_error() {
    let root = tempfile::tempdir().unwrap();
    let (inventory, actor, site_id) = inventory(&root).await;
    let input = DeviceInput {
        role: Some(Role::Router),
        parent_device_id: Some(1),
        ..device(site_id)
    };
    assert!(matches!(
        inventory
            .change(&actor, Change::SaveDevice(None, input))
            .await,
        Err(InventoryError::Input)
    ));
}

#[tokio::test]
async fn ap_site_edit_moves_inherited_and_unassigned_cpes_but_keeps_separate_sites() {
    let root = tempfile::tempdir().unwrap();
    let (inventory, actor, site) = inventory(&root).await;
    let pool = &inventory.store.database;
    let ap = inventory
        .change(&actor, Change::SaveDevice(None, device(site)))
        .await
        .unwrap();
    let mut sites = Vec::new();
    for name in ["Separate", "Unassigned", "New AP site"] {
        sites.push(
            sqlx::query_scalar::<_, i64>("INSERT INTO sites (name) VALUES (?) RETURNING id")
                .bind(name)
                .fetch_one(pool)
                .await
                .unwrap(),
        );
    }
    let mut children = Vec::new();
    for (octet, requested) in [(32, Some(sites[0])), (33, None), (34, Some(sites[1]))] {
        let child = DeviceInput {
            ip: IpAddr::from([192, 0, 2, octet]),
            site_id: requested,
            role: Some(Role::Cpe),
            parent_device_id: Some(ap),
            ..device(site)
        };
        children.push(
            inventory
                .change(&actor, Change::SaveDevice(None, child))
                .await
                .unwrap(),
        );
    }
    let child_sites = || {
        sqlx::query_scalar::<_, i64>(
            "SELECT site_id FROM devices WHERE parent_device_id = ? ORDER BY id",
        )
        .bind(ap)
        .fetch_all(pool)
    };
    assert_eq!(child_sites().await.unwrap(), [sites[0], site, site]);
    sqlx::query("UPDATE devices SET site_id = ? WHERE id = ?")
        .bind(sites[1])
        .bind(children[2])
        .execute(pool)
        .await
        .unwrap();
    inventory
        .change(&actor, Change::SaveDevice(Some(ap), device(sites[2])))
        .await
        .unwrap();
    assert_eq!(child_sites().await.unwrap(), [sites[0], sites[2], sites[2]]);
}
