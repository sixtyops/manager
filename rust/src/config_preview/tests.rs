use axum::body::to_bytes;
use sqlx::sqlite::SqlitePoolOptions;

use super::*;
use crate::recovery::SecretStore;

#[test]
fn preset_preview_request_uses_the_shared_association_schema() {
    let request: Request = serde_json::from_value(json!({
        "scope": {"level": "ap", "id": "12"},
        "apply_method": "live",
        "preset": {
            "preset": {
                "id": "northbound",
                "ap_names_by_direction": {"north": ["AP-N1"]},
                "association_mode": "locked"
            },
            "direction": "north"
        }
    }))
    .expect("preset request parses");
    assert_eq!(
        json!(request.fields().expect("preset fields validate")),
        json!({
            "association": {"mode": "locked", "access_points": ["AP-N1"]}
        })
    );
}

#[test]
fn preset_preview_request_rejects_multiple_payloads() {
    let request: Request = serde_json::from_value(json!({
        "scope": {"level": "ap", "id": "12"},
        "apply_method": "live",
        "standard": {"channel": 6},
        "preset": {
            "preset": {
                "id": "northbound",
                "ap_names_by_direction": {"north": ["AP-N1"]},
                "association_mode": "locked"
            },
            "direction": "north"
        }
    }))
    .expect("request parses");
    assert!(request.fields().is_err());
}

#[tokio::test]
async fn preview_reads_an_exact_secret_and_separates_offline_stale_and_unobserved_cpes() {
    let root = tempfile::tempdir().unwrap();
    let pool = SqlitePoolOptions::new()
        .max_connections(1)
        .connect("sqlite::memory:")
        .await
        .unwrap();
    sqlx::migrate!().run(&pool).await.unwrap();
    let store = SecretStore::open(
        pool.clone(),
        root.path().join("keys"),
        root.path().join("backups"),
    )
    .await
    .unwrap();
    let recovery_key = store.setup(false).await.unwrap();
    store
        .verify(&recovery_key, &crate::auth::Admin::for_test())
        .await
        .unwrap();
    let id = "synthetic-reference";
    let secret = "synthetic-credential";
    let version = store.stage_secret(id, secret.as_bytes()).await.unwrap();
    store.verify_secret(id, version).await.unwrap();
    store.stage_secret(id, b"synthetic-pending").await.unwrap();

    sqlx::raw_sql(
        "INSERT INTO sites (id, name) VALUES (1, 'test');
         INSERT INTO secret_versions VALUES
             ('ap', 1, 'pending', 1, ''), ('offline', 1, 'pending', 1, ''),
             ('stale', 1, 'pending', 1, ''), ('unobserved', 1, 'pending', 1, ''),
             ('online', 1, 'pending', 1, '');
         INSERT INTO devices (id, ip, site_id, vendor, model, role, parent_device_id,
                              secret_id, secret_version, measured_status, observed_at)
         VALUES (1, '127.0.0.1', 1, 'test', 'test', 'ap', NULL, 'ap', 1, NULL, NULL),
                (2, '127.0.0.2', 1, 'test', 'test', 'cpe', 1, 'offline', 1, 'offline', unixepoch()),
                (3, '127.0.0.3', 1, 'test', 'test', 'cpe', 1, 'stale', 1, 'offline', unixepoch()-180),
                (4, '127.0.0.4', 1, 'test', 'test', 'cpe', 1, 'unobserved', 1, NULL, NULL),
                (5, '127.0.0.5', 1, 'test', 'test', 'cpe', 1, 'online', 1, 'online', unixepoch());
         INSERT INTO standard_assignments (scope_level, scope_id, field, value_json, actor)
         VALUES ('global', 'all', 'channel', '0', 'fixture'),
                ('ap', '1', 'channel', '11', 'fixture');
         UPDATE devices SET firmware_version = '1.2.3', last_seen_at = unixepoch() - 2 WHERE id = 2;
         UPDATE devices SET firmware_version = '1.2.3', last_seen_at = unixepoch() - 180 WHERE id = 3;
         UPDATE devices SET firmware_version = '1.2.3', last_seen_at = unixepoch() + 300 WHERE id = 4;
         PRAGMA query_only = ON;",
    ).execute(&pool).await.unwrap();

    let service = approval::Service::new(store).unwrap();
    let run = |payload| async {
        let request = serde_json::from_value(payload).unwrap();
        let admin = Extension(Admin::for_test());
        let response = preview(State(service.clone()), admin, Ok(Json(request)))
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let bytes = to_bytes(response.into_body(), 8192).await.unwrap();
        assert!(!String::from_utf8_lossy(&bytes).contains(id));
        assert!(!String::from_utf8_lossy(&bytes).contains(secret));
        serde_json::from_slice::<Value>(&bytes).unwrap()
    };
    let payload =
        |scope, standard| json!({"scope": scope, "apply_method": "live", "standard": standard});
    let blocked = run(payload(
        json!({"level": "ap", "id": "1"}),
        json!({"channel": 6}),
    ))
    .await;
    assert_eq!(
        blocked["capability_gaps"][0]["reasons"],
        json!(["invalid_saved_assignment"])
    );

    let global = json!({"level": "global", "id": "all"});
    let result = run(payload(
        global.clone(),
        json!({"channel": 6, "snmp": {
            "secret": {"id": id, "version": version}
        }}),
    ))
    .await;
    assert_eq!(
        result["blast_radius"],
        json!({
            "ap_ids": [1], "cpe_count": 4, "offline_cpe_ids": [2], "unknown_cpe_ids": [3, 4]
        })
    );
    assert_eq!(
        result["capability_gaps"][0]["reasons"],
        json!(["firmware_unobserved"])
    );
    assert_firmware_gaps(&result);
    let pending = run(payload(
        global,
        json!({"channel": 6, "snmp": {
            "secret": {"id": id, "version": version + 1}
        }}),
    ))
    .await;
    assert_eq!(
        pending["capability_gaps"][0]["reasons"],
        json!(["firmware_unobserved", "secret_unavailable"])
    );
}

fn assert_firmware_gaps(result: &Value) {
    let gaps = result["capability_gaps"].as_array().unwrap();
    assert_eq!(gaps[1]["device_id"], 2);
    assert_eq!(gaps[1]["firmware"], "1.2.3");
    assert_eq!(gaps[1]["reasons"], json!(["missing_profile"]));
    for (gap, id) in gaps[2..4].iter().zip([3, 4]) {
        assert_eq!(gap["device_id"], id);
        assert!(gap["firmware"].is_null());
        assert_eq!(gap["reasons"], json!(["firmware_unobserved"]));
    }
}
