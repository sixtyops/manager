use serde_json::json;

use crate::{
    auth::Admin,
    recovery::snapshot_tests::{EXPORT, export, verified_store},
    snapshots::web,
};

use super::*;

#[tokio::test]
async fn backup_commits_scrubbed_versions_with_results_and_serves_scoped_history() {
    let root = tempfile::tempdir().unwrap();
    let (store, _) = verified_store(root.path(), &Admin::for_test()).await;
    let columns: Vec<String> = sqlx::query_scalar("SELECT name FROM pragma_table_info('devices')")
        .fetch_all(&store.database)
        .await
        .unwrap();
    for (column, ddl) in [
        (
            "pinned_fingerprint",
            "ALTER TABLE devices ADD COLUMN pinned_fingerprint BLOB",
        ),
        (
            "verified_serial",
            "ALTER TABLE devices ADD COLUMN verified_serial TEXT",
        ),
    ] {
        if !columns.iter().any(|name| name == column) {
            sqlx::query(ddl).execute(&store.database).await.unwrap();
        }
    }
    sqlx::raw_sql(
        "UPDATE devices SET pinned_fingerprint = zeroblob(32), verified_serial = 'fixture-serial';
         UPDATE secret_versions SET state = 'verified';",
    )
    .execute(&store.database)
    .await
    .unwrap();
    let backups = Backups::open(store.clone()).await.unwrap();
    let ip = "192.0.2.1";
    let actor = InventoryActor::for_test();
    let device = {
        let mut conn = store.database.acquire().await.unwrap();
        backups.target(&mut conn, ip).await.unwrap().unwrap()
    };
    let marker = "fixture-password-hash";
    let mut config = export(
        EXPORT,
        json!({
            "name": "original", "users": [{"username": "fixture", "password": marker}],
        }),
    );
    let mut ids = Vec::new();
    for (operation, name, changed) in [
        ("first", "original", true),
        ("repeat", "original", false),
        ("changed", "changed", true),
    ] {
        config["system"]["name"] = json!(name);
        let key = backups.key(ip, &actor, operation).await.unwrap();
        let now = clock();
        let request = LeaseRequest::new(operation, now, now.utc_ms + 5_000).unwrap();
        let lease = backups
            .queue
            .claim_backup(1, "1", &key, &request, clock)
            .await
            .unwrap()
            .unwrap();
        let result = backups
            .finish(
                &lease,
                ip,
                &device,
                &actor,
                operation,
                Ok(config.as_object().unwrap().clone()),
            )
            .await
            .unwrap();
        let Outcome::Saved(decision) = result else {
            unreachable!()
        };
        assert_eq!(decision.changed, changed);
        ids.push(decision.id);
        let persisted = backups.status(&key).await.unwrap().flatten();
        assert!(matches!(persisted, Some(Outcome::Saved(value)) if value.id == decision.id));
    }
    assert_eq!(ids[0], ids[1]);
    assert_ne!(ids[1], ids[2]);

    assert_history(backups, &store, ip, [ids[0], ids[2]], marker).await;
}

async fn assert_history(
    backups: Backups,
    store: &SecretStore,
    ip: &str,
    ids: [i64; 2],
    marker: &str,
) {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let server = tokio::spawn(async move { axum::serve(listener, web::router(backups)).await });
    #[expect(deprecated, reason = "The test uses the workspace ring provider.")]
    let tls = rustls::ClientConfig::builder_with_provider(Arc::new(
        rustls::crypto::ring::default_provider(),
    ))
    .with_safe_default_protocol_versions()
    .unwrap()
    .with_root_certificates(rustls::RootCertStore::empty())
    .with_no_client_auth();
    let client = reqwest::Client::builder()
        .use_preconfigured_tls(tls)
        .no_proxy()
        .timeout(Duration::from_secs(3))
        .build()
        .unwrap();
    let base = format!("http://{address}/api/configs");
    let history = client
        .get(format!("{base}/{ip}?limit=1&offset=1"))
        .send()
        .await
        .unwrap();
    let history: Value = serde_json::from_str(&history.text().await.unwrap()).unwrap();
    assert_eq!(history["history"].as_array().unwrap().len(), 1);
    assert_eq!(history["history"][0]["id"], ids[0]);
    let latest = client
        .get(format!("{base}/{ip}/latest"))
        .send()
        .await
        .unwrap();
    let text = latest.text().await.unwrap();
    let snapshot: Value = serde_json::from_str(&text).unwrap();
    assert_eq!(snapshot["id"], ids[1]);
    assert_eq!(
        snapshot["config_json"]["system"]["users"][0]["password"],
        "[redacted]"
    );
    assert!(!text.contains(marker));
    let version = store.stage_secret("inventory.second", b"{}").await.unwrap();
    sqlx::query(
        "INSERT INTO devices (ip, site_id, vendor, model, role, secret_id, secret_version)
         VALUES ('192.0.2.2', 1, 'tachyon', 'TNA-301', 'ap', 'inventory.second', ?)",
    )
    .bind(version)
    .execute(&store.database)
    .await
    .unwrap();
    let wrong_device = client
        .get(format!("{base}/192.0.2.2/snapshot/{}", ids[1]))
        .send()
        .await
        .unwrap();
    assert_eq!(wrong_device.status(), reqwest::StatusCode::NOT_FOUND);
    server.abort();
    let _ = server.await;
}
