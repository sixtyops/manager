//! Single source of truth for supported vendors and models.
//!
//! Register every supported model here first. The poll SQL, backup,
//! SNMP location extraction, and the Tachyon write gate must agree with
//! this registry. `scripts/lint_vendors.py` enforces the same agreement
//! mechanically, and the conformance tests below fail closed on drift.
//! See `.claude/skills/vendor-driver/SKILL.md` before adding a model.

use crate::read_contract::Role;
use serde_json::Value;

#[path = "cambium/standards.rs"]
mod cambium_standards;
#[path = "tachyon/standards.rs"]
mod tachyon_standards;
#[path = "ubiquiti/standards.rs"]
mod ubiquiti_standards;

/// One supported vendor model and the capabilities proven for it.
///
/// Keep write and firmware flags `false` until live dev-hardware bench
/// proof with two read-backs proves the capability for that exact model.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[allow(clippy::struct_excessive_bools)] // One flag per proven capability.
pub struct ModelSpec {
    pub vendor: Vendor,
    pub model: &'static str,
    pub family: &'static str,
    /// Roles this model can hold. Poll eligibility is generated from this list.
    pub roles: &'static [Role],
    pub supports_backup: bool,
    pub supports_snmp_location: bool,
    pub supports_config_write: bool,
    pub supports_firmware: bool,
    /// The model accepts the exact derived password profile with no truncation.
    pub supports_password_rotation: bool,
}

/// Password form a model must accept for rotation. Lab proof checks length,
/// charset, truncation and lockout threshold before a model enables it.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct PasswordProfile {
    pub length: usize,
    pub charset: &'static [u8],
}

/// Output of the Treehouse KDF: 24 lowercase base32 characters.
pub const DERIVED_PASSWORD_PROFILE: PasswordProfile = PasswordProfile {
    length: 24,
    charset: b"abcdefghijklmnopqrstuvwxyz234567",
};

impl PasswordProfile {
    /// Return true only for an exact match. Never shorten a value to fit.
    #[must_use]
    pub fn accepts(&self, value: &str) -> bool {
        value.len() == self.length && value.bytes().all(|byte| self.charset.contains(&byte))
    }
}

/// The variant order matches VENDORS.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Vendor {
    Tachyon,
    Cambium,
    Ubiquiti,
    Mikrotik,
}

pub(crate) struct VendorDescriptor {
    pub vendor: Vendor,
    pub id: &'static str,
}

pub(crate) const VENDORS: &[VendorDescriptor] = &[
    VendorDescriptor {
        vendor: Vendor::Tachyon,
        id: "tachyon",
    },
    VendorDescriptor {
        vendor: Vendor::Cambium,
        id: "cambium",
    },
    VendorDescriptor {
        vendor: Vendor::Ubiquiti,
        id: "ubiquiti",
    },
    VendorDescriptor {
        vendor: Vendor::Mikrotik,
        id: "mikrotik",
    },
];

impl Vendor {
    /// Match a canonical ID without regard to ASCII case.
    #[must_use]
    pub fn parse(value: &str) -> Option<Self> {
        VENDORS
            .iter()
            .find(|entry| entry.id.eq_ignore_ascii_case(value))
            .map(|entry| entry.vendor)
    }

    #[must_use]
    pub fn as_str(&self) -> &'static str {
        VENDORS[*self as usize].id
    }

    /// The vendor has a proven reader for port link and traffic counters in
    /// this role. Post-update health checks need it.
    pub(crate) fn has_port_telemetry(self, role: Role) -> bool {
        matches!((self, role), (Self::Tachyon, Role::Switch))
    }
}

/// Extract a standard field from a stored config. Unproven shapes stay unknown.
pub(crate) fn extract_standard(vendor: &str, field: &str, config: &Value) -> Option<Value> {
    let root = config.get("native").unwrap_or(config);
    match Vendor::parse(vendor)? {
        Vendor::Tachyon => tachyon_standards::extract(field, root),
        Vendor::Cambium => cambium_standards::extract(field, root),
        Vendor::Ubiquiti => ubiquiti_standards::extract(field, root),
        Vendor::Mikrotik => None,
    }
}

/// A nonempty list of IP address strings, or nothing when any entry is not an IP.
fn ip_list<'a>(servers: impl Iterator<Item = &'a Value>) -> Option<Value> {
    let servers = servers
        .map(|server| {
            server
                .as_str()
                .filter(|server| server.trim().parse::<std::net::IpAddr>().is_ok())
                .map(|server| Value::String(server.trim().to_owned()))
        })
        .collect::<Option<Vec<_>>>()?;
    (!servers.is_empty()).then_some(Value::Array(servers))
}

fn nonempty(value: Option<&Value>) -> Option<Value> {
    value
        .filter(|v| v.as_str().is_some_and(|s| !s.trim().is_empty()))
        .cloned()
}

impl std::fmt::Display for Vendor {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Canonical IDs for callers that enumerate vendors as strings.
pub const SUPPORTED_VENDORS: &[&str] = &{
    let mut ids = [""; VENDORS.len()];
    let mut i = 0;
    while i < ids.len() {
        assert!(VENDORS[i].vendor as usize == i);
        ids[i] = VENDORS[i].id;
        i += 1;
    }
    ids
};

// Download families include models that still need device write proof.
pub(crate) const TNA_30X: &[&str] = &["TNA-301", "TNA-302", "TNA-303X"];
pub(crate) const TNA_303L: &[&str] = &["TNA-303L", "TNA-303L-65", "TNA-303L-65-LIB"];
pub(crate) const TNA_305: &[&str] = &["TNA-305A", "TNA-305X"];
pub(crate) const TNS_100: &str = "TNS-100";

/// Every supported `(vendor, model)` pair. Add new models here first.
pub const SUPPORTED_MODELS: &[ModelSpec] = &[
    ModelSpec {
        vendor: Vendor::Mikrotik,
        model: "CHR",
        family: "routeros",
        roles: &[Role::Router],
        supports_backup: false,
        supports_snmp_location: false,
        supports_config_write: false,
        supports_firmware: false,
        supports_password_rotation: false,
    },
    ModelSpec {
        vendor: Vendor::Mikrotik,
        model: "E60iUGS",
        family: "routeros",
        roles: &[Role::Router],
        supports_backup: false,
        supports_snmp_location: false,
        supports_config_write: false,
        supports_firmware: false,
        supports_password_rotation: false,
    },
    ModelSpec {
        vendor: Vendor::Tachyon,
        model: TNS_100,
        family: "tns-100",
        roles: &[Role::Switch],
        supports_backup: true,
        supports_snmp_location: true,
        supports_config_write: false,
        supports_firmware: false,
        supports_password_rotation: false,
    },
    ModelSpec {
        vendor: Vendor::Tachyon,
        model: "TNA-301",
        family: "tachyon",
        roles: &[Role::Ap, Role::Cpe],
        supports_backup: true,
        supports_snmp_location: true,
        supports_config_write: true,
        supports_firmware: true,
        supports_password_rotation: false,
    },
    ModelSpec {
        vendor: Vendor::Tachyon,
        model: "TNA-303X",
        family: "tachyon",
        roles: &[Role::Ap, Role::Cpe],
        supports_backup: true,
        supports_snmp_location: true,
        supports_config_write: true,
        supports_firmware: true,
        supports_password_rotation: false,
    },
    ModelSpec {
        vendor: Vendor::Tachyon,
        model: "TNA-303L-65",
        family: "tachyon",
        roles: &[Role::Ap, Role::Cpe],
        supports_backup: true,
        supports_snmp_location: true,
        supports_config_write: true,
        supports_firmware: true,
        supports_password_rotation: false,
    },
    // Preliminary: read-only until lab proof on this exact model.
    ModelSpec {
        vendor: Vendor::Tachyon,
        model: "TNA-303L-65-LIB",
        family: "tachyon",
        roles: &[Role::Ap, Role::Cpe],
        supports_backup: true,
        supports_snmp_location: true,
        supports_config_write: false,
        supports_firmware: false,
        supports_password_rotation: false,
    },
    // Preliminary: read-only until lab proof on this exact model.
    ModelSpec {
        vendor: Vendor::Tachyon,
        model: "TNA-305A",
        family: "tna-305",
        roles: &[Role::Ap, Role::Cpe],
        supports_backup: true,
        supports_snmp_location: true,
        supports_config_write: false,
        supports_firmware: false,
        supports_password_rotation: false,
    },
    // Preliminary: read-only until lab proof on this exact model.
    ModelSpec {
        vendor: Vendor::Tachyon,
        model: "TNA-305X",
        family: "tna-305",
        roles: &[Role::Ap, Role::Cpe],
        supports_backup: true,
        supports_snmp_location: true,
        supports_config_write: false,
        supports_firmware: false,
        supports_password_rotation: false,
    },
    ModelSpec {
        vendor: Vendor::Cambium,
        model: "ePMP AC",
        family: "epmp-ac",
        roles: &[Role::Ap, Role::Cpe],
        supports_backup: true,
        supports_snmp_location: true,
        supports_config_write: false,
        supports_firmware: true,
        supports_password_rotation: false,
    },
    ModelSpec {
        vendor: Vendor::Cambium,
        model: "ePMP AX",
        family: "epmp-ax",
        roles: &[Role::Ap, Role::Cpe],
        supports_backup: true,
        supports_snmp_location: true,
        supports_config_write: false,
        supports_firmware: false,
        supports_password_rotation: false,
    },
    ModelSpec {
        vendor: Vendor::Ubiquiti,
        model: "Wave-Nano",
        family: "wave",
        roles: &[Role::Ap, Role::Cpe],
        supports_backup: true,
        supports_snmp_location: true,
        supports_config_write: false,
        supports_firmware: false,
        supports_password_rotation: false,
    },
    ModelSpec {
        vendor: Vendor::Ubiquiti,
        model: "Wave-AP",
        family: "wave",
        roles: &[Role::Ap, Role::Cpe],
        supports_backup: true,
        supports_snmp_location: true,
        supports_config_write: false,
        supports_firmware: false,
        supports_password_rotation: false,
    },
    ModelSpec {
        vendor: Vendor::Ubiquiti,
        model: "Wave-AP-Micro",
        family: "wave",
        roles: &[Role::Ap, Role::Cpe],
        supports_backup: true,
        supports_snmp_location: true,
        supports_config_write: false,
        supports_firmware: true,
        supports_password_rotation: false,
    },
];

/// Return true when `vendor` is a supported vendor. Matching ignores case.
#[must_use]
pub fn is_supported_vendor(vendor: &str) -> bool {
    Vendor::parse(vendor).is_some()
}

/// Find the spec for one `(vendor, model)` pair. Matching ignores case.
#[must_use]
pub fn find_model(vendor: &str, model: &str) -> Option<&'static ModelSpec> {
    let vendor = Vendor::parse(vendor)?;
    SUPPORTED_MODELS
        .iter()
        .find(|spec| spec.vendor == vendor && spec.model.eq_ignore_ascii_case(model))
}

/// Iterate every registered model for one vendor. Matching ignores case.
pub fn models_for_vendor(vendor: &str) -> impl Iterator<Item = &'static ModelSpec> {
    let vendor = Vendor::parse(vendor);
    SUPPORTED_MODELS
        .iter()
        .filter(move |spec| Some(spec.vendor) == vendor)
}

/// Return true when the Tachyon config write gate accepts `model`.
///
/// This is the one allowlist for full-document Tachyon writes. The gate
/// stays fail-closed for unregistered models and for models without
/// proven config-write support.
#[must_use]
pub fn is_supported_tachyon_write_model(model: &str) -> bool {
    find_model("tachyon", model).is_some_and(|spec| spec.supports_config_write)
}

/// Return the password profile for a model that may rotate its password.
/// Fail closed: unregistered or unproven models return `None`.
#[must_use]
pub fn password_profile(vendor: &str, model: &str) -> Option<PasswordProfile> {
    find_model(vendor, model)
        .filter(|spec| spec.supports_password_rotation)
        .map(|_| DERIVED_PASSWORD_PROFILE)
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::{
        DERIVED_PASSWORD_PROFILE, SUPPORTED_MODELS, SUPPORTED_VENDORS, VENDORS, Vendor, find_model,
        is_supported_tachyon_write_model, is_supported_vendor, models_for_vendor, password_profile,
    };
    use crate::queue::poll::poll_sql;
    use crate::read_contract::Role;

    #[test]
    fn vendor_parse_matches_only_canonical_ids_case_insensitively() {
        assert_eq!(Vendor::parse("tachyon"), Some(Vendor::Tachyon));
        assert_eq!(Vendor::parse("CaMbIuM"), Some(Vendor::Cambium));
        assert_eq!(Vendor::parse("Tachyon Networks"), None);
        assert_eq!(find_model("tachyon networks", "TNA-301"), None);
        for value in ["", "  ", "unknown", " tachyon"] {
            assert_eq!(Vendor::parse(value), None);
        }
    }

    #[test]
    fn vendor_ids_are_unique_and_round_trip() {
        let mut ids = std::collections::HashSet::new();
        for entry in VENDORS {
            assert!(ids.insert(entry.id));
            assert_eq!(entry.id, entry.id.to_ascii_lowercase());
            assert_eq!(entry.vendor.as_str(), entry.id);
            assert_eq!(Vendor::parse(entry.vendor.as_str()), Some(entry.vendor));
            assert_eq!(entry.vendor.to_string(), entry.id);
        }
    }

    #[test]
    fn registry_has_no_duplicates_and_only_supported_vendors() {
        assert_eq!(SUPPORTED_MODELS.len(), 14);
        for (index, spec) in SUPPORTED_MODELS.iter().enumerate() {
            assert!(VENDORS.iter().any(|entry| entry.vendor == spec.vendor));
            assert!(
                SUPPORTED_MODELS[index + 1..]
                    .iter()
                    .all(|other| !(other.vendor == spec.vendor
                        && other.model.eq_ignore_ascii_case(spec.model))),
                "duplicate registry entry for {} {}",
                spec.vendor,
                spec.model
            );
        }
        for vendor in SUPPORTED_VENDORS {
            assert!(models_for_vendor(vendor).next().is_some(), "{vendor}");
        }
    }

    #[test]
    fn poll_sql_accepts_every_registered_model_and_rejects_unregistered() {
        let sql = poll_sql("SELECT id FROM devices WHERE ", " AND 1").0;
        for spec in SUPPORTED_MODELS {
            assert!(
                sql.contains(&format!("vendor = '{}'", spec.vendor.as_str())),
                "poll SQL missing vendor {}",
                spec.vendor
            );
            assert!(
                sql.contains(&format!("'{}'", spec.model)),
                "poll SQL missing model {} {}",
                spec.vendor,
                spec.model
            );
        }
        assert!(!sql.contains("TNA-999"));
        assert!(find_model("tachyon", "TNA-999").is_none());
        assert!(find_model("tachyon", "ePMP AX").is_none());
    }

    #[test]
    fn poll_sql_restricts_roles_per_model_group_and_globally() {
        let sql = poll_sql("", "").0;
        assert!(sql.contains("model COLLATE NOCASE IN ('CHR', 'E60iUGS') AND role IN ('router'))"));
        assert!(sql.contains("AND role IN ('ap', 'cpe'))"));
        assert!(sql.ends_with("AND role IN ('ap', 'cpe', 'router', 'switch')"));
        assert!(sql.contains("vendor = 'unknown' COLLATE NOCASE AND model = 'unknown'"));
        assert!(Role::ALL.iter().all(|role| {
            SUPPORTED_MODELS
                .iter()
                .any(|spec| spec.roles.contains(role))
        }));
    }

    #[tokio::test]
    async fn device_roles_table_matches_role_all_and_devices_reference_it() {
        let database = sqlx::sqlite::SqlitePoolOptions::new()
            .max_connections(1)
            .connect("sqlite::memory:")
            .await
            .unwrap();
        sqlx::migrate!().run(&database).await.unwrap();
        let mut stored: Vec<String> = sqlx::query_scalar("SELECT role FROM device_roles")
            .fetch_all(&database)
            .await
            .unwrap();
        stored.sort();
        let mut expected: Vec<String> =
            Role::ALL.iter().map(|role| role.key().to_owned()).collect();
        expected.sort();
        assert_eq!(stored, expected);
        let references: i64 = sqlx::query_scalar(
            "SELECT count(*) FROM pragma_foreign_key_list('devices')
             WHERE \"table\" = 'device_roles' AND \"from\" = 'role' AND \"to\" = 'role'",
        )
        .fetch_one(&database)
        .await
        .unwrap();
        assert_eq!(references, 1);
    }

    #[test]
    fn mikrotik_models_are_poll_only_and_cannot_be_radios() {
        for model in ["chr", "e60iugs"] {
            assert!(find_model("MikroTik", model).is_some_and(|spec| {
                spec.roles == [Role::Router]
                    && !spec.supports_config_write
                    && !spec.supports_firmware
                    && !spec.supports_backup
                    && !spec.supports_snmp_location
            }));
        }
    }

    #[test]
    fn snmp_location_fixtures_match_registered_capabilities() {
        let cases: [(&str, serde_json::Value); 3] = [
            ("tachyon", json!({"general": {"location": "Site A"}})),
            (
                "cambium",
                json!({"native": {"snmpSystemLocation": "Site A"}}),
            ),
            (
                "ubiquiti",
                json!({"services": {"snmpAgent": {"location": "Site A"}}}),
            ),
        ];
        for vendor in SUPPORTED_VENDORS {
            let config = cases
                .iter()
                .find(|(case_vendor, _)| case_vendor == vendor)
                .map(|(_, config)| config.clone());
            for spec in models_for_vendor(vendor) {
                // A model may claim SNMP location only if its vendor has an extractor.
                // A model without proof (a switch) may stay `false` beside its vendor.
                assert!(
                    !spec.supports_snmp_location || config.is_some(),
                    "{vendor} {}",
                    spec.model
                );
            }
            let location = crate::snapshots::scrub::extract_snmp_location(
                vendor,
                config.as_ref().unwrap_or(&json!({})),
            );
            assert_eq!(
                location.as_deref(),
                config.as_ref().map(|_| "Site A"),
                "{vendor}"
            );
        }
    }

    #[test]
    fn every_vendor_is_recognized_by_polling_vendors() {
        let source = include_str!("../polling/vendors.rs");
        for vendor in SUPPORTED_VENDORS {
            assert!(
                source.contains(&format!("\"{vendor}\"")),
                "polling/vendors.rs missing vendor {vendor}"
            );
        }
    }

    #[test]
    fn tachyon_write_gate_is_case_insensitive_and_fail_closed() {
        assert!(is_supported_tachyon_write_model("TNA-301"));
        assert!(is_supported_tachyon_write_model("tna-303x"));
        assert!(is_supported_tachyon_write_model("TNA-303L-65"));
        assert!(!is_supported_tachyon_write_model("ePMP AX"));
        assert!(!is_supported_tachyon_write_model("TNA-303L-65-LIB"));
        assert!(!is_supported_tachyon_write_model("tna-305a"));
        assert!(!is_supported_tachyon_write_model("TNA-999"));
        assert!(!is_supported_tachyon_write_model(""));
    }

    #[test]
    fn preliminary_tachyon_models_are_read_only_radios() {
        for (model, family) in [
            ("TNA-303L-65-LIB", "tachyon"),
            ("TNA-305A", "tna-305"),
            ("tna-305x", "tna-305"),
        ] {
            let spec = find_model("Tachyon", model).unwrap();
            assert_eq!(spec.family, family, "{model}");
            assert_eq!(spec.roles, [Role::Ap, Role::Cpe], "{model}");
            assert!(
                spec.supports_backup && spec.supports_snmp_location,
                "{model}"
            );
            assert!(!spec.supports_config_write, "{model}");
            assert!(!spec.supports_firmware, "{model}");
        }
        assert!(super::TNA_303L.contains(&"TNA-303L-65-LIB"));
        assert_eq!(super::TNA_305, ["TNA-305A", "TNA-305X"]);
    }

    #[test]
    fn firmware_support_is_limited_to_lab_proven_models() {
        let mut proven: Vec<_> = SUPPORTED_MODELS
            .iter()
            .filter(|spec| spec.supports_firmware)
            .map(|spec| (spec.vendor.as_str(), spec.model))
            .collect();
        proven.sort_unstable();
        assert_eq!(
            proven,
            [
                ("cambium", "ePMP AC"),
                ("tachyon", "TNA-301"),
                ("tachyon", "TNA-303L-65"),
                ("tachyon", "TNA-303X"),
                ("ubiquiti", "Wave-AP-Micro"),
            ]
        );
    }

    #[test]
    fn helper_lookups_match_the_registry() {
        assert!(is_supported_vendor("Tachyon"));
        assert!(!is_supported_vendor("bogus-vendor"));
        assert_eq!(
            find_model("CAMBium", "epmp ax").map(|spec| spec.model),
            Some("ePMP AX")
        );
        assert_eq!(models_for_vendor("tachyon").count(), 7);
        assert_eq!(models_for_vendor("cambium").count(), 2);
        assert_eq!(models_for_vendor("ubiquiti").count(), 3);
        assert_eq!(models_for_vendor("bogus").count(), 0);
    }

    #[test]
    fn password_rotation_stays_off_until_lab_proof() {
        assert!(
            SUPPORTED_MODELS
                .iter()
                .all(|spec| !spec.supports_password_rotation)
        );
        assert_eq!(password_profile("tachyon", "TNA-301"), None);
        assert_eq!(password_profile("tachyon", "TNA-999"), None);
        let profile = DERIVED_PASSWORD_PROFILE;
        assert!(profile.accepts("bwmo7lq7sovipqvxjawnmxtg"));
        for rejected in [
            "bwmo7lq7sovipqvxjawnmxt",
            "bwmo7lq7sovipqvxjawnmxtgx",
            "Bwmo7lq7sovipqvxjawnmxtg",
            "bwmo7lq7sovipqvxjawnmxt1",
        ] {
            assert!(!profile.accepts(rejected), "{rejected}");
        }
    }
}
