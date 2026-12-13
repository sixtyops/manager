use super::{Admin, SecretStore, SnapshotError, Value, json, save, verified_store};
use crate::snapshots::scrub::extract_snmp_location;

fn export(location: &str) -> Value {
    json!({
        "_manager_vendor": "mikrotik",
        "native": {
            "snmp": {"enabled": true, "location": location},
            "ip": {"ip-forward": true}
        }
    })
}

async fn router(root: &std::path::Path) -> SecretStore {
    let (store, _) = verified_store(root, &Admin::for_test()).await;
    sqlx::query("UPDATE sites SET name = 'Unassigned' WHERE id = 1")
        .execute(&store.database)
        .await
        .unwrap();
    sqlx::query(
        "UPDATE devices SET vendor = 'mikrotik', model = 'CHR', role = 'router' WHERE id = 1",
    )
    .execute(&store.database)
    .await
    .unwrap();
    store
}

#[test]
fn chr_location_accepts_only_the_unambiguous_native_path() {
    let valid = export("  Lab West  ");
    for config in [&valid, &valid["native"]] {
        assert_eq!(
            extract_snmp_location("MikroTik", config).as_deref(),
            Some("Lab West")
        );
    }
    for invalid in [
        json!({}),
        json!({"snmp": {"location": "  "}}),
        json!({"system": {"location": "Wrong vendor"}}),
        json!({"native": {"services": {"snmp": {"location": "Wrong vendor"}}}}),
        json!({"snmp": {"location": "Lab East"}, "native": valid["native"]}),
    ] {
        assert!(extract_snmp_location("mikrotik", &invalid).is_none());
    }
}

#[tokio::test]
async fn chr_snapshot_is_encrypted_and_only_moves_an_unassigned_router() {
    let root = tempfile::tempdir().unwrap();
    let store = router(root.path()).await;
    let first = save(&store, 10, export("  Lab West  ")).await.unwrap();
    let repeat = save(&store, 20, export("Lab West")).await.unwrap();
    assert!(first.changed && !repeat.changed);
    assert_eq!(first.id, repeat.id);
    let mut tx = store.database.begin().await.unwrap();
    let encrypted: bool = sqlx::query_scalar(
        "SELECT length(ciphertext) > 0 AND instr(ciphertext, 'Lab West') = 0
         FROM config_snapshots WHERE device_id = 1",
    )
    .fetch_one(&mut *tx)
    .await
    .unwrap();
    assert!(encrypted);
    let configs = store.latest_configs_in_tx(&mut tx, &[1]).await.unwrap();
    let expected = json!({"vendor": "mikrotik", "native": export("Lab West")["native"]});
    assert!(
        configs
            .get(&1)
            .is_some_and(|(_, config)| config == &expected)
    );
    tx.rollback().await.unwrap();
    save(&store, 30, export("Lab East")).await.unwrap();
    let site: (String, String) = sqlx::query_as(
        "SELECT s.name, d.observed_snmp_location FROM devices d JOIN sites s ON s.id = d.site_id
         WHERE d.id = 1",
    )
    .fetch_one(&store.database)
    .await
    .unwrap();
    assert_eq!(site, ("Lab West".into(), "Lab East".into()));
}

#[tokio::test]
async fn chr_rejects_extra_fields_and_partial_exports_before_any_storage() {
    let root = tempfile::tempdir().unwrap();
    let store = router(root.path()).await;
    let mut invalid = vec![
        json!({"_manager_vendor":"ubiquiti", "native":{"system":{"location":"Wrong vendor"}}}),
        export(""),
        export("Lab West\n"),
        export("/system script run untrusted"),
        export("password=not-a-site"),
        export(&"A".repeat(121)),
        json!({"_manager_vendor": "mikrotik", "native": [0, 255, 42]}),
    ];
    let marker = "synthetic-canary-7d3a";
    for (path, key) in [
        ("", "script"),
        ("/native", "binary-backup"),
        ("/native/snmp", "community"),
        ("/native/ip", "secret"),
    ] {
        let mut value = export("Lab West");
        value.pointer_mut(path).unwrap()[key] = json!(marker);
        invalid.push(value);
    }
    for (path, key) in [
        ("/native/snmp", "location"),
        ("/native/snmp", "enabled"),
        ("/native/ip", "ip-forward"),
    ] {
        let mut value = export("Lab West");
        let object = value.pointer_mut(path).unwrap().as_object_mut().unwrap();
        object.remove(key);
        invalid.push(value.clone());
        value.pointer_mut(path).unwrap()[key] = json!(1);
        invalid.push(value);
    }
    for value in invalid {
        let result = save(&store, 10, value).await;
        assert!(matches!(result, Err(SnapshotError::Unsupported)));
        assert!(!result.err().unwrap().to_string().contains(marker));
    }
    let untouched: bool = sqlx::query_scalar(
        "SELECT observed_snmp_location IS NULL AND site_id = 1
         AND NOT EXISTS(SELECT 1 FROM config_snapshots)
         AND NOT EXISTS(SELECT 1 FROM config_backup_status)
         FROM devices WHERE id = 1",
    )
    .fetch_one(&store.database)
    .await
    .unwrap();
    assert!(untouched);
}
