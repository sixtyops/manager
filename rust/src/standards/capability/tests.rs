use serde_json::json;

use super::{schema::SchemaError, *};

const KEY: Key<'_> = Key {
    vendor: "Fixture Vendor",
    model: "Fixture AP",
    firmware: "1.2.3",
    role: "ap",
    apply_method: "live",
};

const FIELDS: &[(Field, Support)] = &[
    (Field::Ntp, Support::Classified(ChangeClass::Safe)),
    (
        Field::Channel,
        Support::Classified(ChangeClass::CanBreakCpeLink),
    ),
    (Field::Snmp, Support::Classified(ChangeClass::Unknown)),
    (Field::Accounts, Support::Classified(ChangeClass::Safe)),
    (Field::AdminRadius, Support::Classified(ChangeClass::Safe)),
    (Field::SubscriberRadius, Support::Unsupported),
    (
        Field::Association,
        Support::Classified(ChangeClass::BriefCpeDrop),
    ),
];

const PROFILE: Profile = Profile {
    key: KEY,
    method_minimum: ChangeClass::Safe,
    fields: FIELDS,
    accounts: Some(AccountShape::One),
    passwords: &[
        (
            "admin",
            PasswordRule {
                min_bytes: 8,
                max_bytes: 16,
                required: &[
                    CharacterClass::Uppercase,
                    CharacterClass::Digit,
                    CharacterClass::Punctuation,
                ],
            },
        ),
        (
            "viewer",
            PasswordRule {
                min_bytes: 4,
                max_bytes: 8,
                required: &[CharacterClass::Lowercase],
            },
        ),
    ],
    association_modes: &[
        (AssociationMode::Locked, true),
        (AssociationMode::RoamWithPriority, false),
    ],
};

#[test]
fn highest_field_and_exact_method_minimum_set_class() -> Result<(), SchemaError> {
    let restart = Key {
        apply_method: "restart",
        ..KEY
    };
    let profiles = [
        PROFILE,
        Profile {
            key: restart,
            method_minimum: ChangeClass::BriefCpeDrop,
            ..PROFILE
        },
    ];
    let safe = Draft::standard(&json!({"ntp": "192.0.2.10"}))?;
    let high = Draft::standard(&json!({"ntp": "192.0.2.10", "channel": 11}))?;

    assert_eq!(
        assess_with_profiles(&profiles, KEY, &safe, &[], |_, _| None).class,
        ChangeClass::Safe
    );
    assert_eq!(
        assess_with_profiles(&profiles, restart, &safe, &[], |_, _| None).class,
        ChangeClass::BriefCpeDrop
    );
    assert_eq!(
        assess_with_profiles(&profiles, restart, &high, &[], |_, _| None).class,
        ChangeClass::CanBreakCpeLink
    );
    Ok(())
}

#[test]
fn missing_and_conflicting_evidence_hold_the_target() -> Result<(), SchemaError> {
    let draft = Draft::standard(&json!({"ntp": "192.0.2.10"}))?;
    let held = Assessment {
        class: ChangeClass::Unknown,
        gaps: vec![Gap::MissingProfile],
    };

    for key in [
        Key {
            vendor: "other",
            ..KEY
        },
        Key {
            model: "other",
            ..KEY
        },
        Key {
            firmware: "1.2.4",
            ..KEY
        },
        Key {
            apply_method: "other",
            ..KEY
        },
    ] {
        assert_eq!(
            assess_with_profiles(&[PROFILE], key, &draft, &[], |_, _| None),
            held
        );
    }
    assert_eq!(assess(KEY, &draft, &[], |_, _| None), held);
    assert_eq!(
        assess_with_profiles(&[PROFILE, PROFILE], KEY, &draft, &[], |_, _| None),
        held
    );
    let unknown_method = Profile {
        method_minimum: ChangeClass::Unknown,
        ..PROFILE
    };
    assert_eq!(
        assess_with_profiles(&[unknown_method], KEY, &draft, &[], |_, _| None),
        Assessment {
            class: ChangeClass::Unknown,
            gaps: vec![Gap::UnknownMethodClass]
        },
    );
    Ok(())
}

#[test]
fn duplicate_profile_entries_hold_the_target() -> Result<(), SchemaError> {
    const RULE: PasswordRule = PasswordRule {
        min_bytes: 8,
        max_bytes: 16,
        required: &[],
    };
    let draft = Draft::standard(&json!({"ntp": "192.0.2.10"}))?;
    for profile in [
        Profile {
            fields: &[
                (Field::Ntp, Support::Classified(ChangeClass::Safe)),
                (Field::Ntp, Support::Unsupported),
            ],
            ..PROFILE
        },
        Profile {
            association_modes: &[
                (AssociationMode::Locked, true),
                (AssociationMode::Locked, false),
            ],
            ..PROFILE
        },
        Profile {
            passwords: &[("admin", RULE), ("admin", RULE)],
            ..PROFILE
        },
    ] {
        assert_eq!(
            assess_with_profiles(&[profile], KEY, &draft, &[], |_, _| None),
            Assessment {
                class: ChangeClass::Unknown,
                gaps: vec![Gap::InvalidProfile],
            },
        );
    }
    Ok(())
}

#[test]
fn omitted_and_explicitly_unknown_fields_hold_the_target() -> Result<(), SchemaError> {
    let draft = Draft::standard(&json!({
        "snmp": {"secret": {"id": "test", "version": 1}},
        "syslog": "192.0.2.10"
    }))?;
    assert_eq!(
        assess_with_profiles(&[PROFILE], KEY, &draft, &[], |_, _| None),
        Assessment {
            class: ChangeClass::Unknown,
            gaps: vec![
                Gap::UnknownField(Field::Snmp),
                Gap::UnknownField(Field::Syslog)
            ]
        },
    );
    Ok(())
}

#[test]
fn scope_value_override_preserves_support_and_class() -> Result<(), SchemaError> {
    let inherited = Draft::standard(&json!({"channel": 11}))?;
    let draft = Draft::standard(&json!({"channel": 6}))?;
    assert_eq!(
        assess_with_profiles(&[PROFILE], KEY, &draft, &[inherited], |_, _| None),
        Assessment {
            class: ChangeClass::CanBreakCpeLink,
            gaps: vec![]
        },
    );

    for server in ["192.0.2.10", "192.0.2.11"] {
        let value = json!({"server": server, "secret": {"id": "fixture-radius", "version": 1}});
        let admin = Draft::standard(&json!({"admin_radius": &value}))?;
        let subscriber = Draft::standard(&json!({"subscriber_radius": &value}))?;
        assert_eq!(
            assess_with_profiles(&[PROFILE], KEY, &admin, &[], |_, _| None).class,
            ChangeClass::Safe
        );
        assert_eq!(
            assess_with_profiles(&[PROFILE], KEY, &subscriber, &[], |_, _| None),
            Assessment {
                class: ChangeClass::Unknown,
                gaps: vec![Gap::UnsupportedField(Field::SubscriberRadius)]
            },
        );
    }
    Ok(())
}

#[test]
fn narrower_association_override_preserves_inherited_hold() -> Result<(), SchemaError> {
    let inherited = Draft::standard(&json!({
        "association": {"mode": "roam_with_priority", "access_points": ["ap-1", "ap-2"]}
    }))?;
    let draft = Draft::standard(&json!({
        "association": {"mode": "locked", "access_points": ["ap-1"]}
    }))?;
    assert_eq!(
        assess_with_profiles(&[PROFILE], KEY, &draft, &[inherited], |_, _| None),
        Assessment {
            class: ChangeClass::Unknown,
            gaps: vec![Gap::UnsupportedAssociationMode],
        },
    );
    Ok(())
}

#[test]
fn association_modes_require_independent_evidence() -> Result<(), SchemaError> {
    for (mode, class, gaps) in [
        ("locked", ChangeClass::BriefCpeDrop, vec![]),
        (
            "roam_with_priority",
            ChangeClass::Unknown,
            vec![Gap::UnsupportedAssociationMode],
        ),
        (
            "roam_with_prioritized_fallback",
            ChangeClass::Unknown,
            vec![Gap::UnknownAssociationMode],
        ),
    ] {
        let aps = if mode == "locked" {
            vec!["ap-1"]
        } else {
            vec!["ap-1", "ap-2"]
        };
        let draft = Draft::template(
            &json!({"fields": {"association": {"mode": mode, "access_points": aps}}}),
        )?;
        assert_eq!(
            assess_with_profiles(&[PROFILE], KEY, &draft, &[], |_, _| None),
            Assessment { class, gaps }
        );
    }
    Ok(())
}

#[test]
fn account_shape_and_password_rules_are_independent() -> Result<(), SchemaError> {
    let admin =
        json!({"name": "admin", "kind": "admin", "secret": {"id": "fixture-admin", "version": 2}});
    let viewer =
        json!({"name": "guest", "kind": "viewer", "secret": {"id": "fixture-guest", "version": 3}});
    let draft = Draft::standard(&json!({"accounts": [admin, viewer]}))?;
    let load = |id: &str, version| {
        let value: &[u8] = match (id, version) {
            ("fixture-admin", 2) => b"Example2!",
            ("fixture-guest", 3) => b"test",
            _ => return None,
        };
        Some(Zeroizing::new(value.to_vec()))
    };
    let many = Profile {
        accounts: Some(AccountShape::Many),
        ..PROFILE
    };
    assert_eq!(
        assess_with_profiles(&[many], KEY, &draft, &[], load).class,
        ChangeClass::Safe
    );
    for profile in [
        PROFILE,
        Profile {
            accounts: Some(AccountShape::Fixed(&["admin"])),
            ..PROFILE
        },
    ] {
        let result = assess_with_profiles(&[profile], KEY, &draft, &[], load);
        assert_eq!(
            result,
            Assessment {
                class: ChangeClass::Unknown,
                gaps: vec![Gap::UnsupportedAccountShape]
            }
        );
    }
    let many = Profile {
        accounts: Some(AccountShape::Many),
        ..PROFILE
    };
    for (password, gap) in [
        (
            Some(b"example2".as_slice()),
            Gap::PasswordMissingClass(CharacterClass::Uppercase),
        ),
        (Some(b"Test1".as_slice()), Gap::PasswordTooShort(8)),
        (
            Some(b"Example2!Example2!".as_slice()),
            Gap::PasswordTooLong(16),
        ),
        (None, Gap::PasswordUnavailable),
    ] {
        let result = assess_with_profiles(std::slice::from_ref(&many), KEY, &draft, &[], |_, _| {
            password.map(|bytes| Zeroizing::new(bytes.to_vec()))
        });
        assert_eq!(
            result,
            Assessment {
                class: ChangeClass::Unknown,
                gaps: vec![gap]
            }
        );
    }
    Ok(())
}

#[test]
fn standard_and_template_reject_bad_shapes_without_echoing_input() {
    for (payload, error) in [
        (json!({}), SchemaError::Fields),
        (json!({"test-marker": 1}), SchemaError::UnknownField),
        (json!({"ntp": null}), SchemaError::InvalidField(Field::Ntp)),
        (
            json!({"ntp": "{{site.ntp}}"}),
            SchemaError::InvalidField(Field::Ntp),
        ),
        (
            json!({"snmp": {"secret": {"id": "test-marker", "version": 0}}}),
            SchemaError::InvalidField(Field::Snmp),
        ),
        (
            json!({"accounts": [{"name": "admin", "kind": "admin", "password": "test-marker"}]}),
            SchemaError::InvalidField(Field::Accounts),
        ),
        (
            json!({"association": {"mode": "locked", "access_points": ["a", "b"]}}),
            SchemaError::InvalidField(Field::Association),
        ),
    ] {
        let actual = Draft::standard(&payload).err();
        assert!(actual.as_ref().is_some_and(|error| {
            !format!("{error}").contains("test-marker")
                && !format!("{error:?}").contains("test-marker")
        }));
        assert_eq!(actual, Some(error));
    }
    assert_eq!(
        Draft::template(&json!({"fields": {"channel": 0}})).err(),
        Some(SchemaError::InvalidField(Field::Channel))
    );
    assert_eq!(
        Draft::template(&json!({"fields": {"channel": 11}, "extra": true})).err(),
        Some(SchemaError::Template)
    );
}

pub(crate) const APPROVAL_FIXTURE_KEY: Key<'static> = Key {
    vendor: "approval-fixture",
    model: "test-ap",
    firmware: "1.2.3",
    role: "ap",
    apply_method: "live",
};

const APPROVAL_FIXTURE_PROFILE: Profile = Profile {
    key: APPROVAL_FIXTURE_KEY,
    method_minimum: ChangeClass::Safe,
    fields: &[(Field::Channel, Support::Classified(ChangeClass::Safe))],
    accounts: None,
    passwords: &[],
    association_modes: &[],
};

pub(super) const APPROVAL_FIXTURE_PROFILES: &[Profile] = &[
    APPROVAL_FIXTURE_PROFILE,
    Profile {
        key: Key {
            role: "cpe",
            ..APPROVAL_FIXTURE_KEY
        },
        ..APPROVAL_FIXTURE_PROFILE
    },
];

#[test]
fn tachyon_ap_evidence_holds_a_cpe_with_the_same_model_and_firmware() -> Result<(), SchemaError> {
    let draft = Draft::standard(&json!({"ntp": "192.0.2.10"}))?;
    let ap = Key {
        vendor: "tachyon",
        model: "TNA-301",
        role: "ap",
        firmware: "bench-fixture",
        apply_method: TACHYON_NTP_METHOD,
    };
    for (key, expected) in [
        (ap, ChangeClass::Safe),
        (Key { role: "cpe", ..ap }, ChangeClass::Unknown),
    ] {
        let profile = tachyon_ntp_profile(key, Some("bench-fixture"));
        assert_eq!(
            assess_with_profiles(profile.as_slice(), key, &draft, &[], |_, _| None).class,
            expected
        );
    }
    Ok(())
}

#[test]
fn core_baseline_fields_accept_only_bounded_values() {
    for valid in [
        json!({"timezone": "America/Los_Angeles"}),
        json!({"timezone": "UTC"}),
        json!({"timezone": "PST8PDT,M3.2.0,M11.1.0"}),
        json!({"timezone": "<+0530>-5:30"}),
        json!({"dns": ["192.0.2.53"]}),
        json!({"dns": ["192.0.2.53", "2001:db8::53", "198.51.100.53", "203.0.113.53"]}),
        json!({"client_isolation": true}),
        json!({"https_only": false}),
    ] {
        assert!(Draft::standard(&valid).is_ok(), "{valid}");
    }
    for (invalid, field) in [
        (json!({"timezone": ""}), Field::Timezone),
        (json!({"timezone": "America/New York"}), Field::Timezone),
        (json!({"timezone": "UTC\n"}), Field::Timezone),
        (json!({"timezone": "A".repeat(65)}), Field::Timezone),
        (json!({"timezone": 8}), Field::Timezone),
        (json!({"dns": []}), Field::Dns),
        (json!({"dns": "192.0.2.53"}), Field::Dns),
        (json!({"dns": ["dns.example"]}), Field::Dns),
        (json!({"dns": ["192.0.2.53", "192.0.2.53"]}), Field::Dns),
        (
            json!({"dns": ["192.0.2.1", "192.0.2.2", "192.0.2.3", "192.0.2.4", "192.0.2.5"]}),
            Field::Dns,
        ),
        (json!({"client_isolation": "1"}), Field::ClientIsolation),
        (json!({"https_only": null}), Field::HttpsOnly),
    ] {
        assert_eq!(
            Draft::standard(&invalid).err(),
            Some(SchemaError::InvalidField(field)),
            "{invalid}"
        );
    }
}

#[test]
fn tachyon_holds_core_baseline_fields_without_apply_evidence() -> Result<(), SchemaError> {
    let key = Key {
        vendor: "tachyon",
        model: "TNA-303L-65",
        role: "ap",
        firmware: "bench-fixture",
        apply_method: TACHYON_NTP_METHOD,
    };
    let profile = tachyon_ntp_profile(key, Some("bench-fixture"));
    for (payload, gap) in [
        (
            json!({"timezone": "UTC"}),
            Gap::UnknownField(Field::Timezone),
        ),
        (
            json!({"dns": ["192.0.2.53"]}),
            Gap::UnknownField(Field::Dns),
        ),
        (
            json!({"client_isolation": true}),
            Gap::UnsupportedField(Field::ClientIsolation),
        ),
        (
            json!({"https_only": true}),
            Gap::UnsupportedField(Field::HttpsOnly),
        ),
    ] {
        let draft = Draft::standard(&payload)?;
        assert_eq!(
            assess_with_profiles(profile.as_slice(), key, &draft, &[], |_, _| None),
            Assessment {
                class: ChangeClass::Unknown,
                gaps: vec![gap],
            }
        );
    }
    Ok(())
}
