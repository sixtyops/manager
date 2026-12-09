use argon2::{Argon2, PasswordHasher, password_hash::SaltString};
use serde_json::{Map, Value, json};
use sqlx::{SqlitePool, sqlite::SqliteConnectOptions};

use crate::{auth::Admin, bootstrap::storage::MIGRATIONS, snapshots::Decision};

use super::SecretStore;

const EXPORT: &str = include_str!("../../../tests/fixtures/tachyon/management_zone_dhcp.json");

fn export(config: Value) -> Map<String, Value> {
    let mut value: Map<String, Value> = serde_json::from_str(EXPORT).unwrap();
    value.insert("system".into(), config);
    value
}

async fn save(
    store: &SecretStore,
    at: i64,
    export: Map<String, Value>,
) -> Result<Decision, crate::snapshots::SnapshotError> {
    let _write = store.writes.lock().await;
    let mut tx = store.database.begin_with("BEGIN IMMEDIATE").await?;
    let decision = store.save_config_snapshot(&mut tx, 1, at, export).await?;
    tx.commit().await?;
    Ok(decision)
}

async fn seed_device(store: &SecretStore) {
    let salt = SaltString::encode_b64(b"fixture-salt").unwrap();
    let hash = Argon2::default()
        .hash_password(b"fixture-password", &salt)
        .unwrap();
    sqlx::query("INSERT INTO users (username, password_hash, role) VALUES ('admin', ?, 'admin')")
        .bind(hash.to_string())
        .execute(&store.database)
        .await
        .unwrap();
    let version = store
        .stage_secret("inventory.fixture", b"{}")
        .await
        .unwrap();
    sqlx::query("INSERT INTO sites (id, name) VALUES (1, 'Site')")
        .execute(&store.database)
        .await
        .unwrap();
    sqlx::query(
        "INSERT INTO devices (id, ip, site_id, vendor, model, role, secret_id, secret_version)
         VALUES (1, '192.0.2.1', 1, 'tachyon', 'TNA-301', 'ap', 'inventory.fixture', ?)",
    )
    .bind(version)
    .execute(&store.database)
    .await
    .unwrap();
}

#[tokio::test]
async fn snapshots_deduplicate_across_rotation_and_backup_rejects_damage() {
    let root = tempfile::tempdir().unwrap();
    let pool = SqlitePool::connect_with(
        SqliteConnectOptions::new()
            .filename(root.path().join("manager.db"))
            .create_if_missing(true),
    )
    .await
    .unwrap();
    MIGRATIONS.run(&pool).await.unwrap();
    let store = SecretStore::open(pool, root.path().join("keys"), root.path().join("backups"))
        .await
        .unwrap();
    let key = store.setup(false).await.unwrap();
    let admin = Admin::for_test();
    store.verify(&key, &admin).await.unwrap();
    seed_device(&store).await;

    assert!(save(&store, 0, Map::new()).await.is_err());
    let marker = "fixture-password-hash";
    let original = export(json!({
        "users": [{"password": marker, "username": "fixture-user", "unknown": marker}],
    }));
    let first = save(&store, 1, original.clone()).await.unwrap();
    assert!(first.changed);
    store.rotate_recovery(1, &admin).await.unwrap();
    let repeat = save(&store, 2, original).await.unwrap();
    assert!(!repeat.changed);
    assert_eq!(first.id, repeat.id);

    let (captured, generation, ciphertext): (i64, i64, String) = sqlx::query_as(
        "SELECT captured_at, generation, ciphertext FROM config_snapshots WHERE id = ?",
    )
    .bind(first.id)
    .fetch_one(&store.database)
    .await
    .unwrap();
    assert_eq!(captured, 1);
    assert_eq!(generation, 2);
    let mut connection = store.database.acquire().await.unwrap();
    let (_, keyring) = store.verified_keyring(&mut connection).await.unwrap();
    drop(connection);
    let plaintext = keyring.decrypt(&ciphertext).unwrap();
    let clear = std::str::from_utf8(&plaintext).unwrap();
    assert!(clear.contains("[redacted]"));
    assert!(!clear.contains(marker));
    assert!(!clear.contains("unknown"));

    let changed = save(
        &store,
        3,
        export(json!({"users": [{"username": "fixture-user", "password": "second-fixture-hash"}]})),
    )
    .await
    .unwrap();
    assert!(changed.changed);
    assert_ne!(changed.id, first.id);
    assert_eq!(changed.config_hash, first.config_hash);
    let renamed = save(
        &store,
        4,
        export(json!({
            "name": "second-name",
            "users": [{"username": "fixture-user", "password": "second-fixture-hash"}],
        })),
    )
    .await
    .unwrap();
    assert!(renamed.changed);
    assert_ne!(renamed.config_hash, first.config_hash);
    let mut partial = export(Value::Null);
    partial.get_mut("network").unwrap()["zones"]["wan"]["management"] = json!({});
    assert!(save(&store, 5, partial).await.is_err());
    let count: i64 = sqlx::query_scalar("SELECT count(*) FROM config_snapshots")
        .fetch_one(&store.database)
        .await
        .unwrap();
    assert_eq!(count, 3);

    store.export(2, admin.clone()).await.unwrap();
    assert_eq!(
        store.validate_backup(2, Some(key.clone())).await.unwrap(),
        2
    );
    sqlx::query("UPDATE config_snapshots SET ciphertext = 'corrupt' WHERE id = ?")
        .bind(first.id)
        .execute(&store.database)
        .await
        .unwrap();
    store.export(3, admin).await.unwrap();
    assert!(store.validate_backup(3, Some(key)).await.is_err());
}
