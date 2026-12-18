use argon2::{Argon2, PasswordHasher, password_hash::SaltString};
use serde_json::{Value, json};
use sqlx::{SqlitePool, migrate::Migrator, sqlite::SqliteConnectOptions};
use zeroize::Zeroizing;

use crate::{
    auth::Admin,
    bootstrap::storage::MIGRATIONS,
    snapshots::{Decision, SnapshotError},
};

use super::SecretStore;

const EXPORT: &str = include_str!("../../../tests/fixtures/tachyon/management_zone_dhcp.json");

fn export(network_config: &str, system: Value) -> Value {
    let mut value: Value = serde_json::from_str(network_config).unwrap();
    value["system"] = system;
    value["services"] = json!({"snmp": {
        "enabled": true,
        "v2": {"ro": {"enabled": true, "community": "fixture-community"}},
        "v3": {"rw": {"enabled": false, "user": "fixture-snmp-user"}},
        "use_hw_uptime": false,
    }});
    value
}

async fn save(store: &SecretStore, at: i64, export: Value) -> Result<Decision, SnapshotError> {
    let Value::Object(export) = export else {
        unreachable!();
    };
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

async fn verified_store(root: &std::path::Path, admin: &Admin) -> (SecretStore, Zeroizing<String>) {
    verified_store_with_schema(root, admin, &MIGRATIONS).await
}

async fn verified_store_with_schema(
    root: &std::path::Path,
    admin: &Admin,
    migrations: &Migrator,
) -> (SecretStore, Zeroizing<String>) {
    let pool = SqlitePool::connect_with(
        SqliteConnectOptions::new()
            .filename(root.join("manager.db"))
            .create_if_missing(true),
    )
    .await
    .unwrap();
    migrations.run(&pool).await.unwrap();
    let store = SecretStore::open(pool, root.join("keys"), root.join("backups"))
        .await
        .unwrap();
    let key = store.setup(false).await.unwrap();
    store.verify(&key, admin).await.unwrap();
    seed_device(&store).await;
    (store, key)
}

#[tokio::test]
async fn wave_system_cfg_survives_snapshot_storage_with_secrets_scrubbed() {
    let root = tempfile::tempdir().unwrap();
    let admin = Admin::for_test();
    let (store, _) = verified_store(root.path(), &admin).await;
    sqlx::query("UPDATE devices SET vendor='ubiquiti',model='Wave-AP-Micro' WHERE id=1")
        .execute(&store.database)
        .await
        .unwrap();
    let bytes = include_bytes!("../devices/ubiquiti/fixtures/system.cfg");
    let config = crate::snapshots::native_export("ubiquiti", bytes).unwrap();
    assert!(
        save(&store, 10, Value::Object(config))
            .await
            .unwrap()
            .changed
    );
    let mut tx = store.database.begin().await.unwrap();
    let configs = store.latest_configs_in_tx(&mut tx, &[1]).await.unwrap();
    let (_, saved) = &configs[&1];
    let hostname: String = sqlx::query_scalar("SELECT hostname FROM devices WHERE id = 1")
        .fetch_one(&mut *tx)
        .await
        .unwrap();
    assert_eq!(hostname, "wave-bench-fixture");
    assert_eq!(saved["vendor"], "ubiquiti");
    assert_eq!(saved["native"]["system.hostname"], "wave-bench-fixture");
    assert_eq!(saved["native"]["wireless.1.security.key"], "[redacted]");
    assert_eq!(saved["native"]["users.1.password"], "[redacted]");
}

/// Pre-update capture and scheduled backup both save through
/// `save_config_snapshot`. A TNS-100 export stores scrubbed and syncs identity.
#[tokio::test]
async fn tns100_switch_config_survives_snapshot_storage_with_secrets_scrubbed() {
    let root = tempfile::tempdir().unwrap();
    let admin = Admin::for_test();
    let (store, _) = verified_store(root.path(), &admin).await;
    sqlx::query("UPDATE devices SET model = 'TNS-100', role = 'switch' WHERE id = 1")
        .execute(&store.database)
        .await
        .unwrap();
    let export: Value = serde_json::from_str(include_str!(
        "../../../tests/fixtures/tachyon/switch_config.json"
    ))
    .unwrap();
    assert!(save(&store, 10, export.clone()).await.unwrap().changed);
    assert!(!save(&store, 11, export).await.unwrap().changed);
    let mut tx = store.database.begin().await.unwrap();
    let configs = store.latest_configs_in_tx(&mut tx, &[1]).await.unwrap();
    let (_, saved) = &configs[&1];
    assert!(!saved.to_string().contains("SYNTHETIC-SECRET"));
    assert_eq!(saved["system"]["users"][0]["password"], "[redacted]");
    let (hostname, location): (String, String) =
        sqlx::query_as("SELECT hostname, observed_snmp_location FROM devices WHERE id = 1")
            .fetch_one(&mut *tx)
            .await
            .unwrap();
    assert_eq!(
        (hostname.as_str(), location.as_str()),
        ("fixture-switch-name", "Fixture Tower")
    );
}

#[tokio::test]
async fn restore_recovers_snapshot_history_last_success_and_backup_alert_state() {
    let root = tempfile::tempdir().unwrap();
    let admin = Admin::for_test();
    let (store, key) = verified_store(root.path(), &admin).await;
    let first = export(EXPORT, json!({"users": [{"username": "first"}]}));
    let second = export(EXPORT, json!({"users": [{"username": "second"}]}));
    let first_id = save(&store, 10, first.clone()).await.unwrap().id;
    let second_id = save(&store, 20, second.clone()).await.unwrap().id;
    assert!(!save(&store, 30, second.clone()).await.unwrap().changed);
    sqlx::query("INSERT INTO config_backup_alerts VALUES (1, 2, 1)")
        .execute(&store.database)
        .await
        .unwrap();
    let backup = store.export(1, admin.clone()).await.unwrap();
    assert!(save(&store, 40, first).await.unwrap().changed);

    store.activate(backup, 2, Some(key), &admin).await.unwrap();

    let history: Vec<(i64, i64)> = sqlx::query_as(
        "SELECT id, captured_at FROM config_snapshots WHERE device_id = 1 ORDER BY id",
    )
    .fetch_all(&store.database)
    .await
    .unwrap();
    assert_eq!(history, [(first_id, 10), (second_id, 20)]);
    let last_success: i64 =
        sqlx::query_scalar("SELECT last_success_at FROM config_backup_status WHERE device_id = 1")
            .fetch_one(&store.database)
            .await
            .unwrap();
    assert_eq!(last_success, 30);
    let alert: (i64, bool) =
        sqlx::query_as("SELECT failures, alerted FROM config_backup_alerts WHERE device_id = 1")
            .fetch_one(&store.database)
            .await
            .unwrap();
    assert_eq!(alert, (2, true));
    let repeated = save(&store, 50, second).await.unwrap();
    assert!(!repeated.changed);
    assert_eq!(repeated.id, second_id);
}

#[tokio::test]
async fn restore_from_before_snapshot_migration_clears_live_history_and_status() {
    let root = tempfile::tempdir().unwrap();
    let admin = Admin::for_test();
    let old_schema = Migrator::with_migrations(
        MIGRATIONS
            .iter()
            .take_while(|migration| migration.version < 15)
            .cloned()
            .collect(),
    );
    let (store, key) = verified_store_with_schema(root.path(), &admin, &old_schema).await;
    let backup = store.export(1, admin.clone()).await.unwrap();
    crate::bootstrap::storage::migrate(&store.database)
        .await
        .unwrap();
    let config = export(EXPORT, json!({"users": [{"username": "first"}]}));
    assert!(save(&store, 10, config.clone()).await.unwrap().changed);

    store.activate(backup, 2, Some(key), &admin).await.unwrap();

    let (snapshots, statuses): (i64, i64) = sqlx::query_as(
        "SELECT (SELECT count(*) FROM config_snapshots),
                (SELECT count(*) FROM config_backup_status)",
    )
    .fetch_one(&store.database)
    .await
    .unwrap();
    assert_eq!((snapshots, statuses), (0, 0));
    assert!(save(&store, 20, config).await.unwrap().changed);
}

#[tokio::test]
async fn snapshots_deduplicate_across_rotation_and_backup_rejects_damage() {
    let root = tempfile::tempdir().unwrap();
    let admin = Admin::for_test();
    let (store, key) = verified_store(root.path(), &admin).await;

    assert!(save(&store, 0, json!({})).await.is_err());
    let marker = "fixture-password-hash";
    let original = export(
        EXPORT,
        json!({
            "users": [{"password": marker, "username": "fixture-user", "unknown": marker}],
        }),
    );
    let first = save(&store, 1, original.clone()).await.unwrap();
    assert!(first.changed);
    store.rotate_recovery(1, &admin).await.unwrap();
    let repeat = save(&store, 2, original.clone()).await.unwrap();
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
    assert!(!clear.contains("fixture-community"));
    assert!(!clear.contains("unknown"));

    let mut updated = original;
    updated["system"]["users"][0]["password"] = json!("second-fixture-hash");
    let changed = save(&store, 3, updated).await.unwrap();
    assert!(changed.changed);
    assert_ne!(changed.id, first.id);
    assert_eq!(changed.config_hash, first.config_hash);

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

#[tokio::test]
async fn incomplete_exports_keep_the_latest_snapshot_and_last_success() {
    let root = tempfile::tempdir().unwrap();
    let (store, _) = verified_store(root.path(), &Admin::for_test()).await;
    let original = export(
        EXPORT,
        json!({"users": [{"username": "fixture-user", "level": 0, "password": "fixture-hash"}]}),
    );
    let first = save(&store, 1, original.clone()).await.unwrap();

    for (container, field) in [
        ("", "system"),
        ("/system", "users"),
        ("", "services"),
        ("/services", "snmp"),
        ("/services/snmp", "enabled"),
        ("/network/zones/wan", "management"),
    ] {
        let mut partial = original.clone();
        partial
            .pointer_mut(container)
            .unwrap()
            .as_object_mut()
            .unwrap()
            .remove(field);
        assert!(
            matches!(
                save(&store, 2, partial).await,
                Err(SnapshotError::Unsupported)
            ),
            "{container}/{field}"
        );
    }
    for (path, malformed) in [
        ("/system/users", json!({})),
        ("/system/users", json!([])),
        ("/system/users/0/level", json!("admin")),
        ("/system/users/0/password", json!({})),
        ("/services/snmp/v2", json!([])),
        ("/services/snmp/v3/rw", json!(false)),
        ("/services/snmp/v2/ro/enabled", json!("true")),
        ("/network/zones/wan/management", json!({})),
    ] {
        let mut partial = original.clone();
        *partial.pointer_mut(path).unwrap() = malformed;
        assert!(
            matches!(
                save(&store, 2, partial).await,
                Err(SnapshotError::Unsupported)
            ),
            "{path}"
        );
    }
    let snapshots: Vec<(i64, i64, String)> =
        sqlx::query_as("SELECT id, captured_at, config_hash FROM config_snapshots")
            .fetch_all(&store.database)
            .await
            .unwrap();
    assert_eq!(snapshots, [(first.id, 1, first.config_hash)]);
    let last_success: i64 =
        sqlx::query_scalar("SELECT last_success_at FROM config_backup_status WHERE device_id = 1")
            .fetch_one(&store.database)
            .await
            .unwrap();
    assert_eq!(last_success, 1);
}

#[tokio::test]
async fn each_public_account_or_snmp_change_creates_a_version() {
    let root = tempfile::tempdir().unwrap();
    let (store, _) = verified_store(root.path(), &Admin::for_test()).await;
    let mut config = export(
        include_str!("../../../tests/fixtures/tachyon/management_separate_static.json"),
        json!({"name": "fixture-device", "users": [{
            "username": "fixture-user",
            "password": "fixture-password-hash",
            "level": 0,
            "enabled": true,
            "first_login": false,
        }]}),
    );
    let mut prior = save(&store, 1, config.clone()).await.unwrap();
    for (path, value) in [
        ("/system/name", json!("renamed-fixture")),
        ("/system/users/0/level", json!(9)),
        ("/system/users/0/enabled", json!(false)),
        ("/system/users/0/first_login", json!(true)),
        ("/services/snmp/enabled", json!(false)),
        ("/services/snmp/v2/ro/enabled", json!(false)),
        ("/services/snmp/v3/rw/enabled", json!(true)),
        ("/services/snmp/v3/rw/user", json!("other-snmp-user")),
        ("/services/snmp/use_hw_uptime", json!(true)),
    ] {
        *config.pointer_mut(path).unwrap() = value;
        let next = save(&store, 2, config.clone()).await.unwrap();
        assert!(next.changed, "{path}");
        assert_ne!(next.id, prior.id, "{path}");
        assert_ne!(next.config_hash, prior.config_hash, "{path}");
        prior = next;
    }
}

#[tokio::test]
async fn history_reads_paged_metadata_and_scrubbed_device_snapshots() {
    let root = tempfile::tempdir().unwrap();
    let (store, _) = verified_store(root.path(), &Admin::for_test()).await;
    let first = save(
        &store,
        10,
        export(EXPORT, json!({"users": [{"username": "first"}]})),
    )
    .await
    .unwrap();
    let marker = "fixture-password-hash";
    let latest = save(
        &store,
        20,
        export(
            EXPORT,
            json!({"users": [{"username": "fixture", "password": marker}]}),
        ),
    )
    .await
    .unwrap();

    let version = store.stage_secret("inventory.second", b"{}").await.unwrap();
    sqlx::query(
        "INSERT INTO devices (ip, site_id, vendor, model, role, secret_id, secret_version)
         VALUES ('192.0.2.2', 1, 'tachyon', 'TNA-301', 'ap', 'inventory.second', ?)",
    )
    .bind(version)
    .execute(&store.database)
    .await
    .unwrap();

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let router = crate::snapshots::web::router(store).layer(axum::Extension(
        crate::auth::InventoryActor::admin_for_test(),
    ));
    let server = tokio::spawn(async move { axum::serve(listener, router).await });

    #[expect(deprecated, reason = "The test uses the workspace ring provider.")]
    let tls = rustls::ClientConfig::builder_with_provider(std::sync::Arc::new(
        rustls::crypto::ring::default_provider(),
    ))
    .with_safe_default_protocol_versions()
    .unwrap()
    .with_root_certificates(rustls::RootCertStore::empty())
    .with_no_client_auth();
    let client = reqwest::Client::builder()
        .use_preconfigured_tls(tls)
        .no_proxy()
        .timeout(std::time::Duration::from_secs(3))
        .build()
        .unwrap();
    let base = format!("http://{address}/api/configs");
    let device = format!("{base}/192.0.2.1");

    let history = get_json(&client, &format!("{device}?limit=1&offset=1")).await;
    assert_eq!(
        history,
        json!({"history": [{
            "id": first.id, "captured_at": 10, "config_hash": first.config_hash,
        }]}),
    );

    let snapshot = get_json(&client, &format!("{device}/latest")).await;
    assert_eq!(snapshot["id"], latest.id);
    assert_eq!(snapshot["config_hash"], latest.config_hash);
    assert_eq!(
        snapshot["config_json"]["system"]["users"][0]["password"],
        "[redacted]"
    );
    assert!(!snapshot.to_string().contains(marker));

    let snapshot = get_json(&client, &format!("{device}/snapshot/{}", first.id)).await;
    assert_eq!(snapshot["id"], first.id);

    let wrong_device = client
        .get(format!("{base}/192.0.2.2/snapshot/{}", latest.id))
        .send()
        .await
        .unwrap();
    assert_eq!(wrong_device.status(), reqwest::StatusCode::NOT_FOUND);

    server.abort();
    let _ = server.await;
}

async fn get_json(client: &reqwest::Client, url: &str) -> Value {
    let response = client.get(url).send().await.unwrap();
    assert_eq!(response.status(), reqwest::StatusCode::OK);
    serde_json::from_str(&response.text().await.unwrap()).unwrap()
}

#[tokio::test]
async fn config_content_reads_require_writer_and_history_stays_viewer_readable() {
    use crate::auth::InventoryActor;

    let root = tempfile::tempdir().unwrap();
    let (store, _) = verified_store(root.path(), &Admin::for_test()).await;
    let first = save(
        &store,
        10,
        export(EXPORT, json!({"users": [{"username": "a"}]})),
    )
    .await
    .unwrap();
    let second = save(
        &store,
        20,
        export(EXPORT, json!({"users": [{"username": "b"}]})),
    )
    .await
    .unwrap();
    let client = test_http_client();
    let cases = [
        (
            InventoryActor::viewer_for_test(),
            reqwest::StatusCode::FORBIDDEN,
        ),
        (InventoryActor::for_test(), reqwest::StatusCode::OK),
        (InventoryActor::admin_for_test(), reqwest::StatusCode::OK),
    ];
    for (actor, expected) in cases {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let router = crate::snapshots::web::router(store.clone()).layer(axum::Extension(actor));
        let server = tokio::spawn(async move { axum::serve(listener, router).await });
        let device = format!("http://{address}/api/configs/192.0.2.1");

        let history = client.get(&device).send().await.unwrap();
        assert_eq!(history.status(), reqwest::StatusCode::OK);
        for path in [
            "/latest".to_owned(),
            format!("/snapshot/{}", first.id),
            format!("/diff?a={}&b={}", first.id, second.id),
        ] {
            let response = client.get(format!("{device}{path}")).send().await.unwrap();
            assert_eq!(response.status(), expected, "{path}");
        }

        server.abort();
        let _ = server.await;
    }
}

#[tokio::test]
async fn restore_validates_backup_results_and_preserves_successful_replay() {
    use std::{future::ready, time::Instant};

    use crate::queue::{
        ClaimAudit, ClaimEvent, ClockReading, LeaseRequest, Queue,
        backup::{BackupOutcome, BackupStatus},
    };

    struct NoAudit;

    impl ClaimAudit for NoAudit {
        fn record_claim(
            &self,
            _: &mut sqlx::SqliteConnection,
            _: ClaimEvent<'_>,
        ) -> impl Future<Output = sqlx::Result<()>> + Send {
            ready(Ok(()))
        }
    }

    let root = tempfile::tempdir().unwrap();
    let admin = Admin::for_test();
    let (store, recovery_key) = verified_store(root.path(), &admin).await;
    let now = ClockReading {
        utc_ms: jiff::Timestamp::now().as_millisecond(),
        monotonic: Instant::now(),
    };
    let queue = Queue::new(store.database.clone(), NoAudit, || now)
        .await
        .unwrap();
    let operation = "backup:1:1:restore";
    let request = LeaseRequest::new("first", now, now.utc_ms + 1_000).unwrap();
    let lease = queue
        .claim_backup(1, "1", operation, &request, || now)
        .await
        .unwrap()
        .unwrap();
    let config = export(EXPORT, json!({"users": [{"username": "first"}]}));
    let mut tx = store.database.begin_with("BEGIN IMMEDIATE").await.unwrap();
    let decision = store
        .save_config_snapshot(&mut tx, 1, now.utc_ms, config.as_object().unwrap().clone())
        .await
        .unwrap();
    let success = serde_json::to_string(&BackupOutcome::Saved(Decision {
        id: decision.id,
        changed: decision.changed,
        config_hash: decision.config_hash.clone(),
    }))
    .unwrap();
    queue
        .finish_backup(&mut tx, &lease, &BackupOutcome::Saved(decision), now)
        .await
        .unwrap();
    tx.commit().await.unwrap();
    queue.forget_backup(&lease).await;

    seed_expired_backup_history(&store, now.utc_ms).await;
    let good = store.export(1, admin.clone()).await.unwrap();
    assert_eq!(
        store
            .validate_backup(good, Some(recovery_key.clone()))
            .await
            .unwrap(),
        1
    );

    assert_invalid_backup_results(
        &store,
        &admin,
        &recovery_key,
        lease.job_id(),
        operation,
        &success,
    )
    .await;
    assert_invalid_backup_state_and_times(
        &store,
        &admin,
        &recovery_key,
        lease.job_id(),
        &success,
        now.utc_ms,
    )
    .await;

    store
        .activate(good, 10, Some(recovery_key), &admin)
        .await
        .unwrap();
    assert_eq!(
        queue.backup_status(operation, || now).await.unwrap(),
        BackupStatus::Finished(success)
    );
    assert!(
        queue
            .claim_backup(1, "1", operation, &request, || now)
            .await
            .unwrap()
            .is_none()
    );
    assert_eq!(queue.job_id("backup:1:1:old").await.unwrap(), None);
    assert_eq!(queue.job_id("backup:1:1:expired").await.unwrap(), None);
    assert_eq!(
        queue.backup_status("backup:1:1:old", || now).await.unwrap(),
        BackupStatus::Missing
    );
}

async fn seed_expired_backup_history(store: &SecretStore, now: i64) {
    use crate::queue::backup::retry_cutoff;

    sqlx::query(
        "INSERT INTO queue_jobs (operation_key, site_id, state, created_at, updated_at)
         VALUES ('backup:1:1:old', '1', 'failed', ?1, ?1),
                ('backup:1:1:expired', '1', 'failed', ?2, ?2)",
    )
    .bind(retry_cutoff(now))
    .bind(now)
    .execute(&store.database)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO queue_backup_jobs
         SELECT id, 1, CASE operation_key WHEN 'backup:1:1:old' THEN ? END FROM queue_jobs
         WHERE operation_key IN ('backup:1:1:old', 'backup:1:1:expired')",
    )
    .bind(r#"{"state":"failed","code":"deadline"}"#)
    .execute(&store.database)
    .await
    .unwrap();
}

async fn assert_invalid_backup_state_and_times(
    store: &SecretStore,
    admin: &Admin,
    recovery_key: &Zeroizing<String>,
    job_id: i64,
    success: &str,
    now: i64,
) {
    use crate::queue::backup::retry_cutoff;

    let future = now + 86_400_000;
    sqlx::query("UPDATE queue_backup_jobs SET device_id = 1 WHERE job_id = ?")
        .bind(job_id)
        .execute(&store.database)
        .await
        .unwrap();
    for (id, state, result, created, updated) in [
        (6, "done", None, retry_cutoff(now), retry_cutoff(now)),
        (7, "claimed", Some(success), now, now),
        (8, "done", Some(success), now, future),
        (9, "done", Some(success), future, now),
    ] {
        sqlx::query("UPDATE queue_jobs SET state = ?, created_at = ?, updated_at = ? WHERE id = ?")
            .bind(state)
            .bind(created)
            .bind(updated)
            .bind(job_id)
            .execute(&store.database)
            .await
            .unwrap();
        sqlx::query("UPDATE queue_backup_jobs SET result = ? WHERE job_id = ?")
            .bind(result)
            .bind(job_id)
            .execute(&store.database)
            .await
            .unwrap();
        let backup = store.export(id, admin.clone()).await.unwrap();
        assert!(
            matches!(
                store
                    .validate_backup(backup, Some(recovery_key.clone()))
                    .await,
                Err(super::restore::RestoreError::InvalidBackup)
            ),
            "backup {id}"
        );
        assert!(
            matches!(
                store
                    .activate(backup, id, Some(recovery_key.clone()), admin)
                    .await,
                Err(super::restore::RestoreError::InvalidBackup)
            ),
            "backup {id}"
        );
    }
}

async fn assert_invalid_backup_results(
    store: &SecretStore,
    admin: &Admin,
    recovery_key: &Zeroizing<String>,
    job_id: i64,
    operation: &str,
    success: &str,
) {
    let other_version = store.stage_secret("second-device", b"{}").await.unwrap();
    sqlx::query(
        "INSERT INTO devices (id, ip, site_id, vendor, model, role, secret_id, secret_version)
         VALUES (2, '192.0.2.2', 1, 'tachyon', 'TNA-301', 'ap', 'second-device', ?)",
    )
    .bind(other_version)
    .execute(&store.database)
    .await
    .unwrap();

    for (backup_id, device, key, result) in [
        (2, 1, "backup:2:1:restore", success.to_owned()),
        (3, 2, "backup:2:1:restore", success.to_owned()),
        (
            4,
            1,
            operation,
            format!(
                r#"{{"state":"saved","id":999,"changed":true,"config_hash":"{}"}}"#,
                "a".repeat(64)
            ),
        ),
        (
            5,
            1,
            operation,
            format!(
                r#"{{"state":"saved","id":1,"changed":true,"config_hash":"{}"}}"#,
                "0".repeat(64)
            ),
        ),
    ] {
        sqlx::query("UPDATE queue_jobs SET operation_key = ? WHERE id = ?")
            .bind(key)
            .bind(job_id)
            .execute(&store.database)
            .await
            .unwrap();
        sqlx::query("UPDATE queue_backup_jobs SET device_id = ?, result = ? WHERE job_id = ?")
            .bind(device)
            .bind(result)
            .bind(job_id)
            .execute(&store.database)
            .await
            .unwrap();
        let damaged = store.export(backup_id, admin.clone()).await.unwrap();
        assert!(
            matches!(
                store
                    .validate_backup(damaged, Some(recovery_key.clone()))
                    .await,
                Err(super::restore::RestoreError::InvalidBackup)
            ),
            "backup {backup_id}"
        );
    }
}

#[test]
fn export_slug_and_device_naming_are_safe_and_readable() {
    use crate::snapshots::export::{device_slug, slug};

    assert_eq!(slug("North Tower #1"), "north-tower-1");
    assert_eq!(slug("../etc/passwd"), "etc-passwd");
    assert_eq!(slug("   ---   "), "unnamed");
    assert_eq!(
        device_slug(Some("AP-Sector-1"), "192.0.2.10"),
        "ap-sector-1-192-0-2-10"
    );
    assert_eq!(device_slug(None, "192.0.2.10"), "192-0-2-10");
    assert_eq!(device_slug(Some("192.0.2.10"), "192.0.2.10"), "192-0-2-10");
}

fn parse_stored_zip(bytes: &[u8]) -> std::collections::BTreeMap<String, Vec<u8>> {
    let mut entries = std::collections::BTreeMap::new();
    let mut pos = 0;
    while pos + 4 <= bytes.len() && &bytes[pos..pos + 4] == b"PK\x03\x04" {
        let method = u16::from_le_bytes([bytes[pos + 8], bytes[pos + 9]]);
        assert_eq!(method, 0, "expected STORE method");
        let comp_size = u32::from_le_bytes([
            bytes[pos + 18],
            bytes[pos + 19],
            bytes[pos + 20],
            bytes[pos + 21],
        ]) as usize;
        let name_len = u16::from_le_bytes([bytes[pos + 26], bytes[pos + 27]]) as usize;
        let extra_len = u16::from_le_bytes([bytes[pos + 28], bytes[pos + 29]]) as usize;
        let name_start = pos + 30;
        let data_start = name_start + name_len + extra_len;
        let data_end = data_start + comp_size;
        let name = String::from_utf8(bytes[name_start..name_start + name_len].to_vec()).unwrap();
        let data = bytes[data_start..data_end].to_vec();
        entries.insert(name, data);
        pos = data_end;
    }
    assert!(bytes.len() >= 22);
    assert_eq!(&bytes[bytes.len() - 22..bytes.len() - 18], b"PK\x05\x06");
    entries
}

fn test_http_client() -> reqwest::Client {
    #[expect(deprecated, reason = "The test uses the workspace ring provider.")]
    let tls = rustls::ClientConfig::builder_with_provider(std::sync::Arc::new(
        rustls::crypto::ring::default_provider(),
    ))
    .with_safe_default_protocol_versions()
    .unwrap()
    .with_root_certificates(rustls::RootCertStore::empty())
    .with_no_client_auth();
    reqwest::Client::builder()
        .use_preconfigured_tls(tls)
        .no_proxy()
        .timeout(std::time::Duration::from_secs(3))
        .build()
        .unwrap()
}

async fn seed_two_site_devices(store: &SecretStore) {
    sqlx::query("UPDATE sites SET name = 'North Tower' WHERE id = 1")
        .execute(&store.database)
        .await
        .unwrap();
    sqlx::query("UPDATE devices SET hostname = 'ap-north-1' WHERE id = 1")
        .execute(&store.database)
        .await
        .unwrap();
    let version = store
        .stage_secret("inventory.fixture.south", b"{}")
        .await
        .unwrap();
    sqlx::query("INSERT INTO sites (id, name) VALUES (2, 'South Ridge')")
        .execute(&store.database)
        .await
        .unwrap();
    sqlx::query(
        "INSERT INTO devices (id, ip, site_id, vendor, model, role, hostname, secret_id, secret_version)
         VALUES (2, '192.0.2.2', 2, 'tachyon', 'TNA-301', 'ap', NULL, 'inventory.fixture.south', ?)",
    )
    .bind(version)
    .execute(&store.database)
    .await
    .unwrap();
}

async fn assert_fleet_zip_export(
    client: &reqwest::Client,
    base: &str,
    expected_north_body: &str,
    secret_pw: &str,
) {
    let fleet = client.get(format!("{base}/export")).send().await.unwrap();
    assert_eq!(fleet.status(), reqwest::StatusCode::OK);
    assert_eq!(
        fleet
            .headers()
            .get(reqwest::header::CONTENT_DISPOSITION)
            .unwrap(),
        "attachment; filename=\"fleet-configs.zip\""
    );
    let zip_bytes = fleet.bytes().await.unwrap();
    let repeat_bytes = client
        .get(format!("{base}/export"))
        .send()
        .await
        .unwrap()
        .bytes()
        .await
        .unwrap();
    assert_eq!(zip_bytes, repeat_bytes);

    let archive = parse_stored_zip(&zip_bytes);
    assert_eq!(
        archive.keys().collect::<Vec<_>>(),
        vec![
            "north-tower/ap-north-1-v2-192-0-2-1.json",
            "south-ridge/192-0-2-2.json",
        ]
    );
    assert_eq!(
        archive["north-tower/ap-north-1-v2-192-0-2-1.json"],
        expected_north_body.as_bytes()
    );
    let south_text = String::from_utf8(archive["south-ridge/192-0-2-2.json"].clone()).unwrap();
    assert!(!south_text.contains(secret_pw) && !south_text.contains("fixture-community"));
}

#[tokio::test]
async fn config_download_and_fleet_export_return_readable_scrubbed_files() {
    let root = tempfile::tempdir().unwrap();
    let admin = Admin::for_test();
    let (store, _) = verified_store(root.path(), &admin).await;
    seed_two_site_devices(&store).await;

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let router = crate::snapshots::web::router(store.clone())
        .layer(axum::Extension(crate::auth::InventoryActor::for_test()));
    let server = tokio::spawn(async move { axum::serve(listener, router).await });
    let client = test_http_client();
    let base = format!("http://{address}/api/configs");

    // Empty fleet export returns 404.
    let empty_export = client.get(format!("{base}/export")).send().await.unwrap();
    assert_eq!(empty_export.status(), reqwest::StatusCode::NOT_FOUND);

    let secret_pw = "super-secret-password-999";
    let first = save(
        &store,
        1_735_689_600_000,
        export(
            EXPORT,
            json!({"hostname": "ap-north-1", "users": [{"username": "admin", "password": secret_pw}]}),
        ),
    )
    .await
    .unwrap();
    let latest = save(
        &store,
        1_735_776_000_000,
        export(
            EXPORT,
            json!({"hostname": "ap-north-1-v2", "users": [{"username": "admin", "password": secret_pw}]}),
        ),
    )
    .await
    .unwrap();
    let Value::Object(second_dev_export) = export(
        EXPORT,
        json!({"users": [{"username": "admin", "password": secret_pw}]}),
    ) else {
        unreachable!();
    };
    {
        let _write = store.writes.lock().await;
        let mut tx = store.database.begin_with("BEGIN IMMEDIATE").await.unwrap();
        store
            .save_config_snapshot(&mut tx, 2, 1_735_776_000_000, second_dev_export)
            .await
            .unwrap();
        tx.commit().await.unwrap();
    }

    // Single-device download (latest) is named by site and device, pretty-printed, and scrubbed.
    let single = client
        .get(format!("{base}/192.0.2.1/download"))
        .send()
        .await
        .unwrap();
    assert_eq!(single.status(), reqwest::StatusCode::OK);
    assert_eq!(
        single
            .headers()
            .get(reqwest::header::CONTENT_DISPOSITION)
            .unwrap(),
        "attachment; filename=\"north-tower--ap-north-1-v2-192-0-2-1.json\""
    );
    let single_body = single.text().await.unwrap();
    assert!(single_body.ends_with('\n') && single_body.contains("\n  \""));
    assert!(!single_body.contains(secret_pw) && !single_body.contains("fixture-community"));
    let parsed: Value = serde_json::from_str(&single_body).unwrap();
    assert_eq!(parsed["system"]["hostname"], "ap-north-1-v2");
    assert_eq!(parsed["system"]["users"][0]["password"], "[redacted]");

    // Single-device download for a specific older snapshot works.
    let older = client
        .get(format!(
            "{base}/192.0.2.1/download?snapshot_id={}",
            first.id
        ))
        .send()
        .await
        .unwrap();
    assert_eq!(older.status(), reqwest::StatusCode::OK);
    let older_parsed: Value = serde_json::from_str(&older.text().await.unwrap()).unwrap();
    assert_eq!(older_parsed["system"]["hostname"], "ap-north-1");
    assert_ne!(first.id, latest.id);

    assert_fleet_zip_export(&client, &base, &single_body, secret_pw).await;

    server.abort();
    let _ = server.await;
}
