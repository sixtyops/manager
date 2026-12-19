use serde_json::{Value, json};

use super::*;

fn fixture() -> Value {
    serde_json::from_str(include_str!(
        "../../../tests/fixtures/tachyon/switch_config.json"
    ))
    .unwrap_or_default()
}

fn changes(value: &Value) -> Map<String, Value> {
    value.as_object().cloned().unwrap_or_default()
}

fn patch(value: &Value) -> TachyonConfigPatch {
    TachyonConfigPatch::from_changes(&changes(value)).unwrap_or_default()
}

fn applied(value: &Value, role: Role) -> Value {
    patch(value).apply(&fixture(), role).unwrap_or_default()
}

#[test]
fn fixture_has_every_written_pointer() {
    let before = fixture();
    for path in WRITTEN {
        assert!(before.pointer(path).is_some(), "{path}");
    }
    assert_eq!(before.pointer(TIMEZONE_ADVANCED), Some(&json!(false)));
    assert_eq!(before.pointer(WAN_MODE), Some(&json!("static")));
}

#[test]
fn each_field_changes_only_its_pointers() {
    let cases = [
        (
            json!({"ntp": "192.0.2.9"}),
            vec![(NTP_SERVER, json!("192.0.2.9"))],
        ),
        (
            json!({"syslog": "log.example"}),
            vec![
                (SYSLOG_SERVER, json!("log.example")),
                (SYSLOG_ENABLED, json!(true)),
            ],
        ),
        (
            json!({"timezone": "America/Chicago"}),
            vec![(TIMEZONE_NAME, json!("America/Chicago"))],
        ),
        (
            json!({"dns": ["192.0.2.1", "192.0.2.2"]}),
            vec![(WAN_DNS, json!(["192.0.2.1", "192.0.2.2"]))],
        ),
        (
            json!({"dns": "192.0.2.7"}),
            vec![(WAN_DNS, json!(["192.0.2.7"]))],
        ),
    ];
    let before = fixture();
    for (input, expected) in cases {
        for role in [Role::Ap, Role::Cpe] {
            let desired = applied(&input, role);
            for (path, value) in &expected {
                assert_eq!(desired.pointer(path), Some(value), "{input}");
            }
            let mut restored = desired.clone();
            for (path, _) in &expected {
                if let (Some(slot), Some(old)) = (restored.pointer_mut(path), before.pointer(path))
                {
                    *slot = old.clone();
                }
            }
            assert_eq!(restored, before, "{input}");
        }
    }
}

#[test]
fn multi_field_patch_keeps_secrets_addresses_and_ntp_backup() {
    let before = fixture();
    let desired = applied(
        &json!({
            "ntp": "time.example",
            "syslog": "192.0.2.50",
            "timezone": "Europe/Berlin",
            "dns": ["192.0.2.53"],
        }),
        Role::Ap,
    );
    assert_eq!(desired.pointer(NTP_SERVER), Some(&json!("time.example")));
    assert_eq!(
        desired.pointer("/services/ntp/servers/1"),
        before.pointer("/services/ntp/servers/1")
    );
    assert_eq!(desired.pointer(SYSLOG_SERVER), Some(&json!("192.0.2.50")));
    assert_eq!(
        desired.pointer(TIMEZONE_NAME),
        Some(&json!("Europe/Berlin"))
    );
    assert_eq!(desired.pointer(WAN_DNS), Some(&json!(["192.0.2.53"])));
    for kept in [
        "/system/users",
        "/system/auth",
        "/system/time/timezone",
        "/system/time/adv_tz",
        "/services/snmp",
        "/services/snmp_traps",
        "/services/ssh",
        "/services/http",
        "/services/remote_syslog/port",
        "/network/zones/wan/ip",
        "/network/zones/wan/gateway",
        "/network/zones/wan/dns6",
        "/network/zones/wan/management",
        "/ethernet",
    ] {
        assert_eq!(desired.pointer(kept), before.pointer(kept), "{kept}");
    }
    assert!(preserves_unrelated(&before, &desired));
}

#[test]
fn desired_document_is_stable_for_the_same_patch() {
    let input = json!({"dns": ["192.0.2.1"], "ntp": "192.0.2.9", "syslog": "log.example"});
    let first = serde_json::to_vec(&applied(&input, Role::Ap)).unwrap_or_default();
    let reordered = json!({"syslog": "log.example", "ntp": "192.0.2.9", "dns": "192.0.2.1"});
    let second = serde_json::to_vec(&applied(&reordered, Role::Ap)).unwrap_or_default();
    assert_ne!(first, Vec::<u8>::new());
    assert_eq!(first, second);
    let unchanged = fixture();
    let same =
        TachyonConfigPatch::ntp("192.0.2.123").and_then(|patch| patch.apply(&unchanged, Role::Ap));
    assert_eq!(same, Ok(unchanged));
}

#[test]
fn rejects_unknown_unsupported_and_malformed_fields() {
    let parse = |value: Value| TachyonConfigPatch::from_changes(&changes(&value));
    assert_eq!(parse(json!({})), Err(PatchError::Empty));
    assert_eq!(
        parse(json!({"ntp": "192.0.2.9", "snmp": "public"})),
        Err(PatchError::UnknownField("snmp".into()))
    );
    for field in ["password", "gateway", "ipaddr", "users"] {
        assert_eq!(
            parse(json!({ field: "x" })),
            Err(PatchError::UnknownField(field.into()))
        );
    }
    assert_eq!(
        parse(json!({"client_isolation": true})),
        Err(PatchError::Unsupported("client_isolation"))
    );
    assert_eq!(
        parse(json!({"https_only": true})),
        Err(PatchError::Unsupported("https_only"))
    );
    for (input, field) in [
        (json!({"ntp": ""}), "ntp"),
        (json!({"ntp": 5}), "ntp"),
        (json!({"ntp": "bad host"}), "ntp"),
        (json!({"syslog": "-bad.example"}), "syslog"),
        (json!({"timezone": "Mars/Olympus"}), "timezone"),
        (json!({"timezone": "UTC-8"}), "timezone"),
        (json!({"dns": []}), "dns"),
        (
            json!({"dns": ["192.0.2.1", "192.0.2.2", "192.0.2.3"]}),
            "dns",
        ),
        (json!({"dns": ["2001:db8::1"]}), "dns"),
        (json!({"dns": ["resolver.example"]}), "dns"),
        (json!({"dns": 1}), "dns"),
    ] {
        assert_eq!(
            parse(input.clone()),
            Err(PatchError::Malformed(field)),
            "{input}"
        );
    }
}

#[test]
fn rejects_switch_router_and_missing_or_unsafe_keys() {
    let ntp = patch(&json!({"ntp": "192.0.2.9"}));
    for role in [Role::Switch, Role::Router] {
        assert_eq!(ntp.apply(&fixture(), role), Err(PatchError::Role));
    }
    let mut empty = fixture();
    empty["services"]["ntp"]["servers"] = json!([]);
    assert_eq!(
        ntp.apply(&empty, Role::Ap),
        Err(PatchError::MissingKey("ntp"))
    );
    assert_eq!(
        ntp.apply(&json!({"statusCode": 503}), Role::Ap),
        Err(PatchError::MissingKey("config"))
    );

    let syslog = patch(&json!({"syslog": "192.0.2.50"}));
    let mut missing = fixture();
    if let Some(services) = missing["services"].as_object_mut() {
        services.remove("remote_syslog");
    }
    assert_eq!(
        syslog.apply(&missing, Role::Ap),
        Err(PatchError::MissingKey("syslog"))
    );
    let mut no_enabled = fixture();
    if let Some(remote) = no_enabled["services"]["remote_syslog"].as_object_mut() {
        remote.remove("enabled");
    }
    assert_eq!(
        syslog.apply(&no_enabled, Role::Ap),
        Err(PatchError::MissingKey("syslog"))
    );

    let zone = patch(&json!({"timezone": "America/Chicago"}));
    let mut advanced = fixture();
    advanced["system"]["time"]["use_adv_tz"] = json!(true);
    assert_eq!(
        zone.apply(&advanced, Role::Ap),
        Err(PatchError::MissingKey("timezone"))
    );

    let dns = patch(&json!({"dns": "192.0.2.1"}));
    let mut dhcp = fixture();
    dhcp["network"]["zones"]["wan"]["mode"] = json!("dhcp");
    assert_eq!(
        dns.apply(&dhcp, Role::Cpe),
        Err(PatchError::MissingKey("dns"))
    );
    let mut bad_list = fixture();
    bad_list["network"]["zones"]["wan"]["dns"] = json!("192.0.2.1");
    assert_eq!(
        dns.apply(&bad_list, Role::Cpe),
        Err(PatchError::MissingKey("dns"))
    );
}

#[test]
fn preservation_check_detects_collateral_changes() {
    let before = fixture();
    let mut changed = before.clone();
    changed["network"]["zones"]["wan"]["gateway"] = json!("192.0.2.254");
    assert!(!preserves_unrelated(&before, &changed));
    let mut added = before.clone();
    added["services"]["http"]["https_only"] = json!(true);
    assert!(!preserves_unrelated(&before, &added));
    let mut ntp_only = before.clone();
    ntp_only["services"]["ntp"]["servers"][0] = json!("192.0.2.9");
    assert!(preserves_unrelated(&before, &ntp_only));
}
