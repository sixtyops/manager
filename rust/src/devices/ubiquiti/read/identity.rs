//! Fail-closed hardware identity resolution for Wave devices.
//!
//! Some firmware (for example real `Wave-AP-Micro`) reports
//! `identification.mac` and omits `identification.serialNumber`.
//! Local Ubiquiti Wave firmware (`GET /api/v1.0/device`) exposes no
//! separate `serialNumber` field; its factory EEPROM board identifier
//! is `identification.mac`. See the Ubiquiti Wave namespaced
//! board-identity contract in `docs/rollout-logic.md`: for Wave only,
//! when `serialNumber` is absent, a validated unicast
//! `identification.mac` read after pinned-TLS handshake verification
//! and authenticated login is stored as the explicitly namespaced
//! hardware identity `wave-mac:<UPPERCASE-COLON-MAC>` (for example
//! `wave-mac:AC:8B:A9:BF:C7:95`).
//!
//! A non-empty serial wins; otherwise a valid unicast MAC resolves
//! to that namespaced identity. Anything else resolves to `None`
//! and the caller rejects. Raw or unauthenticated MACs — peer,
//! bridge, and interface MAC aliases — are never accepted as
//! identity; the `wave-mac:` namespace cannot collide with raw
//! serials or mutable MAC aliases.

use std::sync::LazyLock;

use regex::Regex;
use serde::Deserialize;

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct Running {
    #[serde(flatten)]
    pub(super) model: super::Model,
    pub(super) serial_number: Option<String>,
    pub(super) mac: Option<String>,
    pub(super) firmware_version: String,
    #[serde(default)]
    firmware: serde_json::Value,
}

impl Running {
    pub(super) fn platform(&self) -> Option<&'static str> {
        static BUILD: LazyLock<Option<Regex>> = LazyLock::new(|| {
            Regex::new(r"\A([0-9]+\.[0-9]+\.[0-9]+(?:-(?:RC|BETA)[0-9]*)?)(?:\.[0-9a-f]{8}\.[0-9]{6}\.[0-9]{4})?\z").ok()
        });
        let (prefix, build) = self.firmware.as_str()?.split_once(".v")?;
        let version = BUILD.as_ref()?.captures(build)?.get(1)?.as_str();
        if !version.eq_ignore_ascii_case(&self.firmware_version) {
            return None;
        }
        ["MGMP.ipq807x", "GMC.ipq5018", "GMP.ipq806x"]
            .into_iter()
            .find(|known| *known == prefix)
    }
}

/// Resolve the verified serial from the device-reported fields.
///
/// A non-empty trimmed `serial_number` wins and is returned trimmed.
/// Otherwise `mac` must parse as a real 6-byte MAC address; the result
/// is `wave-mac:` followed by the canonical uppercase colon-separated
/// form (see the module contract above). Malformed, all-zero, and
/// multicast (including broadcast) MACs resolve to `None`.
pub(super) fn resolve_hardware_identity(
    serial_number: Option<&str>,
    mac: Option<&str>,
) -> Option<String> {
    if let Some(serial) = serial_number {
        let trimmed = serial.trim();
        if !trimmed.is_empty() {
            return Some(trimmed.to_owned());
        }
    }
    normalize_unicast_mac(mac?).map(|normalized| format!("wave-mac:{normalized}"))
}

/// Return the validated unicast MAC as the only interface MAC, if any.
pub(super) fn interface_macs(mac: Option<&str>) -> Vec<String> {
    mac.and_then(normalize_unicast_mac).into_iter().collect()
}

/// Validate a MAC and return its uppercase colon form.
///
/// Rejects malformed, all-zero, and multicast or broadcast values.
pub(super) fn normalize_unicast_mac(raw: &str) -> Option<String> {
    let raw = raw.trim();
    let hex: String = if raw.len() == 17 {
        let bytes = raw.as_bytes();
        let separator = bytes[2];
        if separator != b':' && separator != b'-' {
            return None;
        }
        let mut hex = String::with_capacity(12);
        for (index, byte) in bytes.iter().enumerate() {
            if index % 3 == 2 {
                if *byte != separator {
                    return None;
                }
            } else {
                hex.push(*byte as char);
            }
        }
        hex
    } else if raw.len() == 12 {
        raw.to_owned()
    } else {
        return None;
    };
    if !hex.bytes().all(|byte| byte.is_ascii_hexdigit()) {
        return None;
    }
    let mut octets = [0_u8; 6];
    for (index, slot) in octets.iter_mut().enumerate() {
        let pair = &hex[index * 2..index * 2 + 2];
        *slot = u8::from_str_radix(pair, 16).ok()?;
    }
    if octets == [0; 6] || octets[0] & 1 != 0 {
        return None;
    }
    Some(
        octets
            .iter()
            .map(|octet| format!("{octet:02X}"))
            .collect::<Vec<_>>()
            .join(":"),
    )
}

#[cfg(test)]
mod tests {
    use super::{Running, resolve_hardware_identity};
    use serde_json::{Value, json};

    fn platform(firmware: &Value, version: &str) -> Option<&'static str> {
        serde_json::from_value::<Running>(json!({
            "family": "wave", "model": "Wave-AP",
            "firmware": firmware, "firmwareVersion": version,
        }))
        .unwrap()
        .platform()
    }

    #[test]
    fn known_builds_identify_platform_even_for_preview_or_withdrawn_versions() {
        assert_eq!(
            platform(&json!("GMC.ipq5018.v4.1.2.df6966da.261019.0949"), "4.1.2"),
            Some("GMC.ipq5018")
        );
        assert_eq!(
            platform(&json!("GMP.ipq806x.v4.1.2"), "4.1.2"),
            Some("GMP.ipq806x")
        );
        assert_eq!(
            platform(
                &json!("MGMP.ipq807x.v4.1.3-RC2.e2f9ef36.261204.1502"),
                "4.1.3-rc2"
            ),
            Some("MGMP.ipq807x")
        );
    }

    #[test]
    fn unknown_or_inconsistent_builds_leave_the_platform_unset() {
        for value in [
            Value::Null,
            json!(true),
            json!({"prefix": "MGMP.ipq807x"}),
            json!("MGMP.ipq807x.v4.1.1"),
            json!("MGMP.ipq807x.v4.1.2.bad"),
            json!("MGMP.ipq5018.v4.1.2"),
            json!("XGMP.ipq806x.v4.1.2"),
            json!("MW.ipq53xx.v4.1.2"),
            json!("GMC.ipq5018.v4.1.2 extra"),
        ] {
            assert_eq!(platform(&value, "4.1.2"), None);
        }
        assert_eq!(platform(&json!("MGMP.ipq807x.vbad"), "bad"), None);
    }

    #[test]
    fn serial_takes_precedence() {
        assert_eq!(
            resolve_hardware_identity(Some(" FIXTURE-SERIAL "), Some("ac:8b:a9:bf:c7:95")),
            Some("FIXTURE-SERIAL".to_owned())
        );
    }

    #[test]
    fn mac_fallback_normalizes_all_forms() {
        for raw in [
            "ac:8b:a9:bf:c7:95",
            "AC:8B:A9:BF:C7:95",
            "ac-8b-a9-bf-c7-95",
            "AC8BA9BFC795",
            "ac8ba9bfc795",
            " ac:8b:a9:bf:c7:95 ",
        ] {
            assert_eq!(
                resolve_hardware_identity(None, Some(raw)),
                Some("wave-mac:AC:8B:A9:BF:C7:95".to_owned()),
                "raw={raw}"
            );
            assert_eq!(
                resolve_hardware_identity(Some("  "), Some(raw)),
                Some("wave-mac:AC:8B:A9:BF:C7:95".to_owned()),
                "blank serial raw={raw}"
            );
        }
    }

    #[test]
    fn mac_fallback_is_namespaced_not_raw() {
        assert_eq!(
            resolve_hardware_identity(None, Some("ac:8b:a9:bf:c7:95")),
            Some("wave-mac:AC:8B:A9:BF:C7:95".to_owned())
        );
        assert_ne!(
            resolve_hardware_identity(None, Some("ac:8b:a9:bf:c7:95")),
            Some("AC:8B:A9:BF:C7:95".to_owned())
        );
    }

    #[test]
    fn multicast_mac_rejects() {
        for mac in ["01:00:5e:00:00:01", "33:33:00:00:00:01"] {
            assert_eq!(
                resolve_hardware_identity(None, Some(mac)),
                None,
                "multicast mac={mac}"
            );
            assert_eq!(
                resolve_hardware_identity(Some(""), Some(mac)),
                None,
                "blank serial multicast mac={mac}"
            );
        }
    }

    #[test]
    fn missing_or_dummy_mac_rejects() {
        for mac in [
            None,
            Some(""),
            Some("  "),
            Some("00:00:00:00:00:00"),
            Some("000000000000"),
            Some("ff:ff:ff:ff:ff:ff"),
            Some("FFFFFFFFFFFF"),
            Some("not-a-mac"),
            Some("ac:8b:a9:bf:c7"),
            Some("ac:8b:a9:bf:c7:95:01"),
            Some("ac:8b:a9:bf:c7:9g"),
            Some("ac:8b-a9:bf-c7:95"),
            Some("ac8ba9bfc79"),
            Some("ac8ba9bfc7955"),
        ] {
            assert_eq!(resolve_hardware_identity(None, mac), None, "mac={mac:?}");
            assert_eq!(
                resolve_hardware_identity(Some(""), mac),
                None,
                "blank serial mac={mac:?}"
            );
        }
    }
}
