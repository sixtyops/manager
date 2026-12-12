use super::*;
use sqlx::sqlite::SqlitePoolOptions;

fn tachyon_config() -> Value {
    let mut config: Value = serde_json::from_str(include_str!(
        "../../../../tests/fixtures/tachyon/management_zone_dhcp.json"
    ))
    .unwrap();
    config["system"] = json!({"users":[{"username":"operator"}]});
    config["services"] = json!({
        "ntp":{"servers":["time.example"]},
        "snmp":{"enabled":true,"v2":{"ro":{"enabled":true,"community":"community"}}}
    });
    config
}

#[test]
fn extracts_vendor_fields_and_honors_disabled_services() {
    let tachyon = json!({"services": {
        "ntp":{"servers":["time.example"]},
        "remote_syslog":{"enabled":false,"server":"log.example"},
        "snmp":{"enabled":true,"v2":{"ro":{"enabled":false,"community":"secret"}}}
    }});
    assert_eq!(
        extract("tachyon", "ntp", &tachyon),
        Some(json!("time.example"))
    );
    assert_eq!(extract("tachyon", "syslog", &tachyon), None);
    assert_eq!(extract("tachyon", "snmp", &tachyon), None);
    let epmp = json!({"device_props":{"systemNtpServerPrimaryIP":"192.0.2.10","syslogServerIPFirst":"192.0.2.20","syslogServerTypeFirst":"0","snmpReadOnlyCommunity":"[redacted]"}});
    assert_eq!(extract("cambium", "ntp", &epmp), Some(json!("192.0.2.10")));
    assert_eq!(extract("cambium", "syslog", &epmp), None);
    assert_eq!(extract("cambium", "snmp", &epmp), Some(json!("[redacted]")));
    let wave = json!({"services":{"ntpClient":{"enabled":true,"server":"time.wave"},"systemLog":{"enabled":true,"remoteIp":"192.0.2.30"},"snmpAgent":{"enabled":false,"community":"private"}}});
    assert_eq!(extract("ubiquiti", "ntp", &wave), Some(json!("time.wave")));
    assert_eq!(
        extract("ubiquiti", "syslog", &wave),
        Some(json!("192.0.2.30"))
    );
    assert_eq!(extract("ubiquiti", "snmp", &wave), None);
}

#[test]
fn snmp_assessments_never_return_secret_values() {
    let device = Device {
        id: 1,
        ip: "192.0.2.1".into(),
        vendor: "tachyon".into(),
        model: "TNA-303L-65".into(),
        site_id: 1,
        parent_device_id: None,
        group_id: None,
    };
    let assignment = Assignment {
        id: 1,
        scope_level: "global".into(),
        scope_id: "all".into(),
        field: "snmp".into(),
        value_json: Some("\"private-expected\"".into()),
        secret_id: None,
        secret_version: None,
        revision: 1,
    };
    let config = json!({"services":{"snmp":{"enabled":true,"v2":{"ro":{"enabled":true,"community":"private-observed"}}}}});
    let item = assess(&device, &assignment, Some(&(10, config)), 20, 60_000);
    let encoded = serde_json::to_string(&item).unwrap();
    assert_eq!(item.observed, None);
    assert_eq!(item.expected, json!("[redacted]"));
    assert!(!encoded.contains("private-expected"));
    assert!(!encoded.contains("private-observed"));
}

#[tokio::test]
async fn evaluate_fleet_drift_pages_two_thousand_devices() {
    let root = tempfile::tempdir().unwrap();
    let pool = SqlitePoolOptions::new()
        .max_connections(1)
        .connect("sqlite::memory:")
        .await
        .unwrap();
    sqlx::migrate!().run(&pool).await.unwrap();
    let store = SecretStore::open(pool, root.path().join("keys"), root.path().join("backups"))
        .await
        .unwrap();
    let recovery_key = store.setup(false).await.unwrap();
    store
        .verify(&recovery_key, &crate::auth::Admin::for_test())
        .await
        .unwrap();
    sqlx::query("INSERT INTO sites (id,name) VALUES (1,'scale')")
        .execute(&store.database)
        .await
        .unwrap();
    sqlx::query("INSERT INTO standard_assignments (scope_level,scope_id,field,value_json,actor) VALUES ('global','all','ntp','\"time.example\"','test')").execute(&store.database).await.unwrap();
    sqlx::query("INSERT INTO standard_assignments (scope_level,scope_id,field,value_json,actor) VALUES ('site','1','ntp','\"time.example\"','test')").execute(&store.database).await.unwrap();
    let export = tachyon_config().as_object().unwrap().clone();
    for id in 1..=2_000_i64 {
        let secret_id = format!("device-{id}");
        let ip = format!("192.0.{}.{}", id / 256, id % 256);
        sqlx::query("INSERT INTO secret_versions VALUES (?,1,'pending',1,'')")
            .bind(&secret_id)
            .execute(&store.database)
            .await
            .unwrap();
        sqlx::query("INSERT INTO devices (id,ip,site_id,vendor,model,role,secret_id,secret_version) VALUES (?, ?, 1, 'tachyon', 'TNA-303L-65', 'ap', ?, 1)").bind(id).bind(ip).bind(&secret_id).execute(&store.database).await.unwrap();
        let _write = store.writes.lock().await;
        let mut tx = store.database.begin_with("BEGIN IMMEDIATE").await.unwrap();
        store
            .save_config_snapshot(&mut tx, id, 10_000_000, export.clone())
            .await
            .unwrap();
        tx.commit().await.unwrap();
    }
    sqlx::query("INSERT INTO standard_assignments (scope_level,scope_id,field,value_json,actor) VALUES ('ap','2000','ntp','\"time.example\"','test')")
        .execute(&store.database)
        .await
        .unwrap();
    let filters = Filters {
        offset: Some(0),
        limit: Some(200),
        device_id: None,
        vendor: None,
        status: None,
        max_age_seconds: None,
    };
    let first = store
        .evaluate_fleet_drift(&filters, 10_030_000)
        .await
        .unwrap();
    assert_eq!(first.summary.total, 2_000);
    assert_eq!(first.summary.compliant, 2_000);
    assert_eq!(first.items.len(), 200);
    assert_eq!(first.items[0].device_id, 1);
    assert_eq!(first.items[0].source_level, "site");
    assert_eq!(first.items[199].device_id, 200);
    assert_eq!(first.next_offset, Some(200));
    let last_filters = Filters {
        offset: Some(1_800),
        ..filters.clone()
    };
    let last = store
        .evaluate_fleet_drift(&last_filters, 10_030_000)
        .await
        .unwrap();
    assert_eq!(last.items.last().map(|item| item.device_id), Some(2_000));
    assert_eq!(last.items.last().unwrap().source_level, "ap");
    assert_eq!(last.next_offset, None);
    let stale_filters = Filters {
        max_age_seconds: Some(86_400),
        ..filters
    };
    let stale = store
        .evaluate_fleet_drift(&stale_filters, 10_060_001)
        .await
        .unwrap();
    assert_eq!(stale.summary.unknown, 2_000);
    assert_eq!(stale.summary.compliant, 0);
    assert_eq!(stale.items[0].source, "stale");
    assert_eq!(stale.items[0].observed, None);
}
