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
    assert_eq!(
        extract("Tachyon", "ntp", &tachyon),
        Some(json!("time.example"))
    );
    assert_eq!(extract("CAMBIUM", "ntp", &epmp), Some(json!("192.0.2.10")));
    assert_eq!(
        extract("Ubiquiti", "syslog", &wave),
        Some(json!("192.0.2.30"))
    );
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

async fn seed_mixed_drift_fixture() -> (tempfile::TempDir, SecretStore) {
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
    sqlx::query("INSERT INTO sites (id, name) VALUES (1, 'mixed')")
        .execute(&store.database)
        .await
        .unwrap();

    for (id, ip, vendor, model, role, parent_id) in [
        (1_i64, "192.0.2.1", "tachyon", "TNA-303L-65", "ap", None),
        (
            2_i64,
            "192.0.2.2",
            "tachyon",
            "TNA-303L-65",
            "cpe",
            Some(1_i64),
        ),
        (3_i64, "192.0.2.3", "mikrotik", "CHR", "router", None),
        (4_i64, "192.0.2.4", "tachyon", "TNA-303L-65", "router", None),
    ] {
        let secret_id = format!("device-{id}");
        sqlx::query("INSERT INTO secret_versions VALUES (?, 1, 'verified', 1, '')")
            .bind(&secret_id)
            .execute(&store.database)
            .await
            .unwrap();
        sqlx::query(
            "INSERT INTO devices (id, ip, site_id, vendor, model, role, parent_device_id, secret_id, secret_version)
             VALUES (?, ?, 1, ?, ?, ?, ?, ?, 1)",
        )
        .bind(id)
        .bind(ip)
        .bind(vendor)
        .bind(model)
        .bind(role)
        .bind(parent_id)
        .bind(&secret_id)
        .execute(&store.database)
        .await
        .unwrap();
    }

    for (scope_level, scope_id) in [
        ("global", "all"),
        ("site", "1"),
        ("vendor", "mikrotik"),
        ("vendor", "tachyon"),
        ("model", "mikrotik:CHR"),
        ("ap", "1"),
        ("cpe", "2"),
    ] {
        sqlx::query(
            "INSERT INTO standard_assignments (scope_level, scope_id, field, value_json, actor)
             VALUES (?, ?, 'ntp', '\"time.example\"', 'test')",
        )
        .bind(scope_level)
        .bind(scope_id)
        .execute(&store.database)
        .await
        .unwrap();
    }

    let compliant_export = tachyon_config().as_object().unwrap().clone();
    let mut drifted_value = tachyon_config();
    drifted_value["services"]["ntp"]["servers"] = json!(["drift.example"]);
    let drifted_export = drifted_value.as_object().unwrap().clone();
    {
        let _write = store.writes.lock().await;
        let mut tx = store.database.begin_with("BEGIN IMMEDIATE").await.unwrap();
        store
            .save_config_snapshot(&mut tx, 1, 10_000_000, compliant_export)
            .await
            .unwrap();
        store
            .save_config_snapshot(&mut tx, 2, 10_000_000, drifted_export)
            .await
            .unwrap();
        tx.commit().await.unwrap();
    }
    (root, store)
}

#[tokio::test]
async fn evaluate_fleet_drift_excludes_routers_from_items_counts_filters_and_pagination() {
    let (_root, store) = seed_mixed_drift_fixture().await;
    let base = Filters {
        offset: None,
        limit: None,
        device_id: None,
        vendor: None,
        status: None,
        max_age_seconds: None,
    };
    let ids = |r: &Response| -> Vec<i64> { r.items.iter().map(|i| i.device_id).collect() };

    let all = store.evaluate_fleet_drift(&base, 10_030_000).await.unwrap();
    assert_eq!(
        (
            all.summary.total,
            all.summary.compliant,
            all.summary.drift,
            all.summary.unknown,
            all.total,
        ),
        (2, 1, 1, 0, 2)
    );
    assert_eq!(ids(&all), vec![1, 2]);
    assert_eq!(all.items[0].status, Status::Compliant);
    assert_eq!(all.items[1].status, Status::Drift);

    for filters in [
        Filters {
            device_id: Some(3),
            ..base.clone()
        },
        Filters {
            device_id: Some(4),
            ..base.clone()
        },
        Filters {
            vendor: Some("mikrotik".into()),
            ..base.clone()
        },
        Filters {
            status: Some("unknown".into()),
            ..base.clone()
        },
    ] {
        let empty = store
            .evaluate_fleet_drift(&filters, 10_030_000)
            .await
            .unwrap();
        assert_eq!((empty.summary.unknown, empty.total), (0, 0));
        assert!(empty.items.is_empty());
    }

    let tachyon = store
        .evaluate_fleet_drift(
            &Filters {
                vendor: Some("tachyon".into()),
                ..base.clone()
            },
            10_030_000,
        )
        .await
        .unwrap();
    assert_eq!((tachyon.summary.total, ids(&tachyon)), (2, vec![1, 2]));

    let page1 = store
        .evaluate_fleet_drift(
            &Filters {
                offset: Some(0),
                limit: Some(1),
                ..base.clone()
            },
            10_030_000,
        )
        .await
        .unwrap();
    assert_eq!(
        (page1.total, page1.next_offset, ids(&page1)),
        (2, Some(1), vec![1])
    );

    let page2 = store
        .evaluate_fleet_drift(
            &Filters {
                offset: Some(1),
                limit: Some(1),
                ..base
            },
            10_030_000,
        )
        .await
        .unwrap();
    assert_eq!(
        (page2.total, page2.next_offset, ids(&page2)),
        (2, None, vec![2])
    );
}

#[tokio::test]
async fn evaluate_fleet_drift_matches_vendor_filter_case_insensitively() {
    let (_root, store) = seed_mixed_drift_fixture().await;
    let filters = Filters {
        offset: None,
        limit: None,
        device_id: None,
        vendor: Some("Tachyon".into()),
        status: None,
        max_age_seconds: None,
    };
    let mixed = store
        .evaluate_fleet_drift(&filters, 10_030_000)
        .await
        .unwrap();
    let ids: Vec<i64> = mixed.items.iter().map(|item| item.device_id).collect();
    assert_eq!((mixed.summary.total, ids), (2, vec![1, 2]));
}

type Expected = [(&'static str, Option<Value>); 7];

/// Seed real export shapes with synthetic secrets and baseline values.
/// `None` marks a field that the vendor export cannot prove.
fn vendor_round_trip_fixture(vendor: &str) -> Option<(serde_json::Map<String, Value>, Expected)> {
    match vendor {
        "tachyon" => Some(tachyon_round_trip()),
        "cambium" => Some(cambium_round_trip()),
        "ubiquiti" => Some(ubiquiti_round_trip()),
        _ => None,
    }
}

fn tachyon_round_trip() -> (serde_json::Map<String, Value>, Expected) {
    {
        let mut config = tachyon_config();
        config["system"] = json!({
            "users": [{
                "username": "operator",
                "password": "SYNTHETIC-SECRET-tachyon-password"
            }],
            "time": {
                "adv_tz": "CST6CDT,M3.2.0,M11.1.0",
                "time": "2025-01-01 00:00:00",
                "timezonename": "America/Chicago",
                "use_adv_tz": false
            }
        });
        config["network"]["zones"]["wan"]["dhcp"] = json!({"custom_dns": true});
        config["network"]["zones"]["wan"]["dns"] = json!(["192.0.2.53", "2001:db8::53"]);
        config["services"] = json!({
            "ntp": {"servers": ["192.0.2.10"]},
            "remote_syslog": {
                "enabled": true,
                "server": "192.0.2.20",
                "prefix": "SYNTHETIC-SECRET-tachyon-syslog-prefix"
            },
            "snmp": {
                "enabled": true,
                "v2": {"ro": {"enabled": true, "community": "SYNTHETIC-SECRET-tachyon-snmp"}}
            },
            "cloud": {"enabled": false, "key": "SYNTHETIC-SECRET-tachyon-cloud"}
        });
        let Value::Object(map) = config else {
            unreachable!()
        };
        (
            map,
            [
                ("ntp", Some(json!("192.0.2.10"))),
                ("syslog", Some(json!("192.0.2.20"))),
                ("snmp", Some(json!("[redacted]"))),
                ("timezone", Some(json!("America/Chicago"))),
                ("dns", Some(json!(["192.0.2.53", "2001:db8::53"]))),
                ("client_isolation", None),
                ("https_only", None),
            ],
        )
    }
}

fn cambium_round_trip() -> (serde_json::Map<String, Value>, Expected) {
    {
        let mut props: Value = serde_json::from_str(include_str!(
            "../../../../docs/vendors/fixtures/cambium/epmp-ac/cpe-5.12.0.json"
        ))
        .unwrap();
        for (key, value) in [
            ("systemNtpServerPrimaryIP", "192.0.2.11"),
            ("syslogServerTypeFirst", "1"),
            ("syslogServerIPFirst", "192.0.2.21"),
            ("networkBridgeDNSIPAddrPrimary", "192.0.2.54"),
            ("networkBridgeDNSIPAddrSecondary", ""),
            ("systemConfigTimezone", "America/Chicago"),
            ("wirelessStaIsolate", "1"),
            ("webService", "1"),
            ("snmpReadOnlyCommunity", "SYNTHETIC-SECRET-cambium-snmp"),
            ("snmpReadWriteCommunity", "SYNTHETIC-SECRET-cambium-snmp-rw"),
            (
                "wirelessInterfaceEncryptionKey",
                "SYNTHETIC-SECRET-cambium-psk",
            ),
            ("wirelessRadiusPassword", "SYNTHETIC-SECRET-cambium-radius"),
            (
                "cambiumCNSDeviceAgentPassword",
                "SYNTHETIC-SECRET-cambium-cloud",
            ),
            ("cambiumTR069ACSPassword", "SYNTHETIC-SECRET-cambium-acs"),
        ] {
            assert!(props.get(key).is_some(), "fixture lacks {key}");
            props[key] = json!(value);
        }
        let raw = serde_json::to_vec(&json!({"success": 1, "device_props": props})).unwrap();
        let map = crate::snapshots::native_export("cambium", &raw).unwrap();
        (
            map,
            [
                ("ntp", Some(json!("192.0.2.11"))),
                ("syslog", Some(json!("192.0.2.21"))),
                ("snmp", Some(json!("[redacted]"))),
                ("timezone", None),
                ("dns", Some(json!(["192.0.2.54"]))),
                ("client_isolation", None),
                ("https_only", None),
            ],
        )
    }
}

fn ubiquiti_round_trip() -> (serde_json::Map<String, Value>, Expected) {
    {
        let mut native: Value = serde_json::from_str(include_str!(
            "../../../../docs/vendors/fixtures/ubiquiti/wave/ap-micro-4.1.2.json"
        ))
        .unwrap();
        native["system"]["timezone"] = json!("America/Chicago");
        native["system"]["password"] = json!("SYNTHETIC-SECRET-wave-password");
        native["network"]["dnsServers"] = json!(["192.0.2.55", "2001:db8::55"]);
        for interface in native["wireless"]["interfaces"].as_array_mut().unwrap() {
            interface["clientIsolation"] = json!(true);
            interface["encryption"]["passphrase"] = json!("SYNTHETIC-SECRET-wave-key");
        }
        native["services"] = json!({
            "ntpClient": {"enabled": true, "server": "192.0.2.12"},
            "systemLog": {"enabled": true, "remoteIp": "192.0.2.22"},
            "snmpAgent": {"enabled": true, "community": "SYNTHETIC-SECRET-wave-snmp"}
        });
        let raw = serde_json::to_vec(&native).unwrap();
        let map = crate::snapshots::native_export("ubiquiti", &raw).unwrap();
        (
            map,
            [
                ("ntp", Some(json!("192.0.2.12"))),
                ("syslog", Some(json!("192.0.2.22"))),
                ("snmp", Some(json!("[redacted]"))),
                ("timezone", None),
                ("dns", Some(json!(["192.0.2.55", "2001:db8::55"]))),
                ("client_isolation", Some(json!(true))),
                ("https_only", None),
            ],
        )
    }
}

async fn open_drift_test_store() -> (tempfile::TempDir, SecretStore) {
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
    sqlx::query("INSERT INTO sites (id, name) VALUES (1, 'conformance')")
        .execute(&store.database)
        .await
        .unwrap();
    (root, store)
}

#[tokio::test]
async fn scrub_to_drift_round_trip_covers_every_backup_vendor_and_redacts_secrets() {
    use crate::devices::registry::{SUPPORTED_VENDORS, models_for_vendor};

    let (_root, store) = open_drift_test_store().await;
    let backup_vendors: Vec<&str> = SUPPORTED_VENDORS
        .iter()
        .copied()
        .filter(|vendor| models_for_vendor(vendor).any(|spec| spec.supports_backup))
        .collect();
    assert_ne!(backup_vendors, [] as [&str; 0]);

    for (idx, vendor) in backup_vendors.into_iter().enumerate() {
        let device_id = i64::try_from(idx + 1).unwrap();
        let fixture = vendor_round_trip_fixture(vendor);
        assert!(
            fixture.is_some(),
            "missing scrub-to-drift conformance fixture for {vendor}"
        );
        let (export, expected) = fixture.unwrap();
        let model = models_for_vendor(vendor)
            .find(|spec| spec.supports_backup)
            .unwrap()
            .model;
        let secret_id = format!("vendor-secret-{device_id}");
        sqlx::query("INSERT INTO secret_versions VALUES (?, 1, 'verified', 1, '')")
            .bind(&secret_id)
            .execute(&store.database)
            .await
            .unwrap();
        sqlx::query(
            "INSERT INTO devices (id, ip, site_id, vendor, model, role, secret_id, secret_version)
             VALUES (?, ?, 1, ?, ?, 'ap', ?, 1)",
        )
        .bind(device_id)
        .bind(format!("192.0.2.{}", idx + 10))
        .bind(vendor)
        .bind(model)
        .bind(&secret_id)
        .execute(&store.database)
        .await
        .unwrap();

        let write = store.writes.lock().await;
        let mut tx = store.database.begin_with("BEGIN IMMEDIATE").await.unwrap();
        store
            .save_config_snapshot(&mut tx, device_id, 10_000_000, export)
            .await
            .unwrap();
        let configs = store
            .latest_configs_in_tx(&mut tx, &[device_id])
            .await
            .unwrap();
        tx.commit().await.unwrap();
        drop(write);

        let (_, scrubbed) = &configs[&device_id];
        let encoded = serde_json::to_string(scrubbed).unwrap();
        assert!(
            !encoded.contains("SYNTHETIC-SECRET"),
            "secret survived scrub for {vendor}: {encoded}"
        );
        for (field, value) in expected {
            assert_eq!(extract(vendor, field, scrubbed), value, "{vendor} {field}");
        }
    }
}

#[tokio::test]
async fn evaluate_fleet_drift_tracks_tachyon_syslog_from_scrubbed_snapshots() {
    let (_root, store) = open_drift_test_store().await;
    sqlx::query(
        "INSERT INTO standard_assignments (scope_level, scope_id, field, value_json, actor)
         VALUES ('global', 'all', 'syslog', '\"192.0.2.20\"', 'test')",
    )
    .execute(&store.database)
    .await
    .unwrap();

    let cases = [
        (
            1_i64,
            true,
            "192.0.2.20",
            Status::Compliant,
            Some(json!("192.0.2.20")),
        ),
        (
            2_i64,
            true,
            "192.0.2.99",
            Status::Drift,
            Some(json!("192.0.2.99")),
        ),
        (3_i64, false, "192.0.2.20", Status::Unknown, None),
    ];
    for (id, enabled, server, _, _) in &cases {
        let secret_id = format!("syslog-device-{id}");
        sqlx::query("INSERT INTO secret_versions VALUES (?, 1, 'verified', 1, '')")
            .bind(&secret_id)
            .execute(&store.database)
            .await
            .unwrap();
        sqlx::query(
            "INSERT INTO devices (id, ip, site_id, vendor, model, role, secret_id, secret_version)
             VALUES (?, ?, 1, 'tachyon', 'TNA-303L-65', 'ap', ?, 1)",
        )
        .bind(id)
        .bind(format!("192.0.2.{id}"))
        .bind(&secret_id)
        .execute(&store.database)
        .await
        .unwrap();
        let mut config = tachyon_config();
        config["services"]["remote_syslog"] = json!({"enabled": enabled, "server": server});
        let Value::Object(export) = config else {
            unreachable!()
        };
        let _write = store.writes.lock().await;
        let mut tx = store.database.begin_with("BEGIN IMMEDIATE").await.unwrap();
        store
            .save_config_snapshot(&mut tx, *id, 10_000_000, export)
            .await
            .unwrap();
        tx.commit().await.unwrap();
    }

    let filters = Filters {
        offset: None,
        limit: None,
        device_id: None,
        vendor: Some("tachyon".into()),
        status: None,
        max_age_seconds: None,
    };
    let drift = store
        .evaluate_fleet_drift(&filters, 10_030_000)
        .await
        .unwrap();
    assert_eq!(
        (
            drift.summary.compliant,
            drift.summary.drift,
            drift.summary.unknown
        ),
        (1, 1, 1)
    );
    for (item, (_, _, _, expected_status, expected_observed)) in drift.items.iter().zip(cases) {
        assert_eq!(item.status, expected_status, "device {}", item.device_id);
        assert_eq!(
            item.observed, expected_observed,
            "device {}",
            item.device_id
        );
    }
}

fn tachyon_core(time: Value, wan: Value) -> Value {
    let mut config = json!({"system": {}, "network": {"zones": {}}});
    config["system"]["time"] = time;
    config["network"]["zones"]["wan"] = wan;
    config
}

fn tachyon_static_dns() -> Value {
    tachyon_core(
        json!({}),
        json!({"mode": "static", "dns": ["192.0.2.53", "2001:DB8::53"]}),
    )
}

fn wave_core(dns: Value, isolation: [bool; 2]) -> Value {
    let mut config = json!({"vendor": "ubiquiti", "native": {
        "network": {},
        "system": {"timezone": "America/Chicago"},
        "wireless": {"interfaces": [
            {"apMode": true, "clientIsolation": isolation[0]},
            {"apMode": true, "clientIsolation": isolation[1]},
            {"apMode": false, "clientIsolation": !isolation[0]}
        ]}
    }});
    config["native"]["network"]["dnsServers"] = dns;
    config
}

fn epmp_core(primary: &str) -> Value {
    json!({"vendor": "cambium", "native": {
        "networkBridgeDNSIPAddrPrimary": primary,
        "networkBridgeDNSIPAddrSecondary": "192.0.2.54",
        "systemConfigTimezone": "America/Chicago",
        "wirelessStaIsolate": "1",
        "webService": "1"
    }})
}

fn assert_core_cases(field: &str, cases: Vec<(&str, Value, Value, Status)>) {
    for (vendor, expected, config, status) in cases {
        let device = Device {
            id: 1,
            ip: "192.0.2.1".into(),
            vendor: vendor.into(),
            model: "fixture".into(),
            site_id: 1,
            parent_device_id: None,
            group_id: None,
        };
        let assignment = Assignment {
            id: 1,
            scope_level: "global".into(),
            scope_id: "all".into(),
            field: field.into(),
            value_json: Some(expected.to_string()),
            secret_id: None,
            secret_version: None,
            revision: 1,
        };
        let item = assess(&device, &assignment, Some(&(10, config)), 20, 60_000);
        let source = if status == Status::Unknown {
            "missing"
        } else {
            "device_readback"
        };
        assert_eq!(
            (item.status, item.source.as_str()),
            (status, source),
            "{vendor} {field} {expected}"
        );
    }
}

#[test]
fn timezone_reports_compliant_drift_and_unknown() {
    let zone = json!("America/Chicago");
    assert_core_cases(
        "timezone",
        vec![
            (
                "tachyon",
                zone.clone(),
                tachyon_core(
                    json!({"timezonename": "America/Chicago", "use_adv_tz": false}),
                    json!({}),
                ),
                Status::Compliant,
            ),
            (
                "tachyon",
                zone.clone(),
                tachyon_core(
                    json!({"timezonename": "America/Chicago", "adv_tz": "UTC0", "use_adv_tz": true}),
                    json!({}),
                ),
                Status::Drift,
            ),
            (
                "tachyon",
                zone.clone(),
                tachyon_core(json!({}), json!({})),
                Status::Unknown,
            ),
            (
                "ubiquiti",
                zone.clone(),
                wave_core(json!([]), [true, true]),
                Status::Unknown,
            ),
            ("cambium", zone, epmp_core(""), Status::Unknown),
        ],
    );
}

#[test]
fn timezone_requires_explicit_selector() {
    let zone = json!("America/Chicago");
    assert_core_cases(
        "timezone",
        [
            json!({"timezonename": "America/Chicago", "adv_tz": "UTC0"}),
            json!({"timezonename": "America/Chicago", "use_adv_tz": "false"}),
            json!({"timezonename": "America/Chicago", "use_adv_tz": true}),
            json!({"adv_tz": "America/Chicago", "use_adv_tz": false}),
        ]
        .into_iter()
        .map(|time| {
            (
                "tachyon",
                zone.clone(),
                tachyon_core(time, json!({})),
                Status::Unknown,
            )
        })
        .collect(),
    );
}

#[test]
fn dns_requires_recognized_wan_mode() {
    let expected = json!(["192.0.2.53"]);
    assert_core_cases(
        "dns",
        [
            json!({"dns": expected}),
            json!({"mode": "pppoe", "dhcp": {"custom_dns": true}, "dns": expected}),
            json!({"mode": true, "dns": expected}),
            json!({"mode": "dhcp", "dns": expected}),
            json!({"mode": "dhcp", "dhcp": {"custom_dns": "true"}, "dns": expected}),
        ]
        .into_iter()
        .map(|wan| {
            (
                "tachyon",
                expected.clone(),
                tachyon_core(json!({}), wan),
                Status::Unknown,
            )
        })
        .collect(),
    );
}

#[test]
fn dns_reports_compliant_drift_and_unknown() {
    let one = json!(["192.0.2.53"]);
    let wave_one = json!(["192.0.2.55"]);
    let dhcp = |custom: bool| {
        tachyon_core(
            json!({}),
            json!({"mode": "dhcp", "dhcp": {"custom_dns": custom}, "dns": ["192.0.2.53"]}),
        )
    };
    assert_core_cases(
        "dns",
        vec![
            (
                "tachyon",
                json!(["192.0.2.53", "2001:db8::53"]),
                tachyon_static_dns(),
                Status::Compliant,
            ),
            (
                "tachyon",
                json!(["2001:db8::53", "192.0.2.53"]),
                tachyon_static_dns(),
                Status::Drift,
            ),
            ("tachyon", one.clone(), dhcp(false), Status::Unknown),
            ("tachyon", one, dhcp(true), Status::Compliant),
            (
                "ubiquiti",
                wave_one.clone(),
                wave_core(wave_one.clone(), [true, true]),
                Status::Compliant,
            ),
            (
                "ubiquiti",
                wave_one.clone(),
                wave_core(json!([]), [true, true]),
                Status::Unknown,
            ),
            (
                "ubiquiti",
                wave_one,
                wave_core(json!(["dns.example"]), [true, true]),
                Status::Unknown,
            ),
            (
                "cambium",
                json!(["192.0.2.53", "192.0.2.54"]),
                epmp_core("192.0.2.53"),
                Status::Compliant,
            ),
            (
                "cambium",
                json!(["192.0.2.53", "192.0.2.54"]),
                epmp_core(""),
                Status::Drift,
            ),
        ],
    );
}

#[test]
fn client_isolation_reports_compliant_drift_and_unknown() {
    assert_core_cases(
        "client_isolation",
        vec![
            (
                "ubiquiti",
                json!(true),
                wave_core(json!([]), [true, true]),
                Status::Compliant,
            ),
            (
                "ubiquiti",
                json!(true),
                wave_core(json!([]), [false, false]),
                Status::Drift,
            ),
            (
                "ubiquiti",
                json!(true),
                wave_core(json!([]), [true, false]),
                Status::Drift,
            ),
            ("cambium", json!(true), epmp_core(""), Status::Unknown),
            (
                "tachyon",
                json!(true),
                tachyon_static_dns(),
                Status::Unknown,
            ),
        ],
    );
}

#[test]
fn https_only_stays_unknown_without_a_proven_export_key() {
    assert_core_cases(
        "https_only",
        vec![
            (
                "ubiquiti",
                json!(true),
                wave_core(json!([]), [true, true]),
                Status::Unknown,
            ),
            ("cambium", json!(true), epmp_core(""), Status::Unknown),
            (
                "tachyon",
                json!(true),
                tachyon_static_dns(),
                Status::Unknown,
            ),
        ],
    );
}
