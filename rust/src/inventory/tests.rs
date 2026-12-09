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

    let inventory = Inventory::new(store);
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
        site_id,
        vendor: "tachyon".into(),
        model: "TNA-301".into(),
        role: Role::Ap,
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
async fn an_old_credential_claim_cannot_replace_inventory_status() {
    use crate::{
        polling::clock,
        queue::{LeaseRequest, PollAudit, Queue},
        read_contract::{Identity, Role as DeviceRole},
    };

    let root = tempfile::tempdir().unwrap();
    let (inventory, actor, site_id) = inventory(&root).await;
    let id = inventory
        .change(&actor, Change::SaveDevice(None, device(site_id)))
        .await
        .unwrap();
    let queue = Queue::new(inventory.store.database.clone(), PollAudit, clock)
        .await
        .unwrap();
    let devices = inventory.due_polls(0).await.unwrap();
    let snapshot = &devices[0];
    let now = clock();
    let request = LeaseRequest::new("test", now, now.utc_ms + 10_000).unwrap();
    let lease = queue
        .claim_poll(id, snapshot.revision, &site_id.to_string(), &request, clock)
        .await
        .unwrap()
        .unwrap();
    inventory
        .change(&actor, Change::SaveDevice(Some(id), device(site_id)))
        .await
        .unwrap();
    let result = PollResult::Verified {
        identity: Identity {
            model: "TNA-301".into(),
            serial: "stale-serial".into(),
            role: DeviceRole::Ap,
            firmware: "stale-version".into(),
        },
        timestamp: now.utc_ms / 1000,
    };
    assert!(
        !inventory
            .record_poll_status(&queue, &lease, snapshot, &result)
            .await
            .unwrap()
    );
    assert!(!inventory.poll_has_observation(id).await.unwrap());
    let state: String = sqlx::query_scalar("SELECT state FROM queue_jobs WHERE id = ?")
        .bind(lease.job_id())
        .fetch_one(&inventory.store.database)
        .await
        .unwrap();
    assert_eq!(state, "failed");
}
