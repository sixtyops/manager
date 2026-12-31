use std::{collections::BTreeMap, net::IpAddr};

use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use sha2::{Digest, Sha256};
use zeroize::Zeroizing;

use super::SnapshotError;

const MARKER: &str = "[redacted]";

#[derive(Deserialize, Serialize, PartialEq)]
pub(super) struct Payload {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) private_export: Option<Zeroizing<String>>,
    pub(super) config: Value,
    pub(super) tags: BTreeMap<String, [u8; 32]>,
}

/// AP and CPE exports use the same structure. TNS-100 switch exports differ
/// only in the WAN zone shape. Require WAN management, a nonempty account list, and an SNMP block with an enable flag. SNMP version
/// and access blocks are optional objects.
pub(super) fn scrub(
    export: Map<String, Value>,
    device: i64,
    key: &[u8; 32],
) -> Result<Payload, SnapshotError> {
    if let Some(vendor) = export.get("_manager_vendor").and_then(Value::as_str) {
        if !matches!(vendor, "cambium" | "ubiquiti") {
            return Err(SnapshotError::Unsupported);
        }
        let native = export.get("native").ok_or(SnapshotError::Unsupported)?;
        let mut tags = BTreeMap::new();
        let config = scrub_native(native, device, key, "", &mut tags)?;
        return Ok(Payload {
            private_export: None,
            config: serde_json::json!({"vendor": vendor, "native": config}),
            tags,
        });
    }
    if export.contains_key("statusCode") {
        return Err(SnapshotError::Unsupported);
    }
    let source = Value::Object(export);
    let mut config = scrub_network(&source)?;
    if let Some(location) = source.pointer("/general/location") {
        if !location.is_string() {
            return Err(SnapshotError::Unsupported);
        }
        config["general"] = serde_json::json!({"location": location});
    }

    let mut tags = BTreeMap::new();
    config["system"] = scrub_system(&source["system"], device, key, &mut tags)?;
    for (section, field) in [("system", "hostname"), ("general", "name")] {
        if let Some(name) = source[section][field].as_str() {
            config[section][field] = Value::String(name.into());
        }
    }
    config["services"]["snmp"] = scrub_snmp(&source["services"]["snmp"])?;
    if let Some(server) = source
        .pointer(crate::tachyon::NTP_SERVER)
        .filter(|value| standard_value("ntp", value))
    {
        config["services"]["ntp"] = serde_json::json!({"servers": [server]});
    }
    if let Some(syslog) = scrub_remote_syslog(&source["services"]["remote_syslog"]) {
        config["services"]["remote_syslog"] = syslog;
    }
    if let Some(time) = scrub_time(&source["system"]["time"]) {
        config["system"]["time"] = time;
    }
    let wan = &source["network"]["zones"]["wan"];
    if let Some(dns) = wan.get("dns").filter(|value| standard_value("dns", value)) {
        config["network"]["zones"]["wan"]["dns"] = dns.clone();
    }
    if let Some(custom) = wan
        .pointer("/dhcp/custom_dns")
        .filter(|value| value.is_boolean())
    {
        config["network"]["zones"]["wan"]["dhcp"] = serde_json::json!({"custom_dns": custom});
    }
    for path in [
        "/services/snmp/community",
        "/services/snmp/v2_ro_community",
        "/services/snmp/v2_rw_community",
        "/services/snmp/v2/ro/community",
        "/services/snmp/v2/rw/community",
        "/services/snmp/v3/ro/password",
        "/services/snmp/v3/rw/password",
    ] {
        if let Some(value) = source.pointer(path) {
            if !value.is_string() {
                return Err(SnapshotError::Unsupported);
            }
            let tag = redact(value, device, path, key)?;
            tags.insert(path.into(), tag);
            let mut destination = &mut config;
            for field in path[1..].split('/') {
                destination = &mut destination[field];
            }
            *destination = Value::String(MARKER.into());
        }
    }
    config.sort_all_objects();
    Ok(Payload {
        config,
        tags,
        private_export: None,
    })
}

pub(super) fn hostname(vendor: &str, config: &Value) -> Option<String> {
    let paths: &[&str] = match vendor.to_ascii_lowercase().as_str() {
        "tachyon" => &["/system/name", "/system/hostname", "/general/name"],
        "cambium" => &["/native/systemConfigDeviceName", "/native/snmpSystemName"],
        "ubiquiti" => &["/native/system/hostname", "/native/system.hostname"],
        _ => return None,
    };
    paths.iter().find_map(|path| {
        let name = config.pointer(path)?.as_str()?.trim();
        (!name.is_empty() && name != MARKER && !name.chars().any(char::is_control))
            .then(|| name.chars().take(253).collect())
    })
}

/// Read the radio-reported SNMP `sysLocation` from a scrubbed config.
///
/// Known vendors check only their own paths. The `unknown` or unrecognized
/// vendor case tries every known path. Native Cambium and Ubiquiti configs
/// nest under `native`, so both shapes are accepted. Returns the trimmed
/// location, or `None` when every candidate is missing or blank.
pub(crate) fn extract_snmp_location(vendor: &str, config: &Value) -> Option<String> {
    const TACHYON: [&str; 3] = [
        "/services/snmp/location",
        "/system/location",
        "/general/location",
    ];
    // `native_export` stores the ePMP `device_props` object as `native`.
    const CAMBIUM: [&str; 2] = ["/snmpSystemLocation", "/sysLocation"];
    const UBIQUITI: [&str; 2] = ["/services/snmpAgent/location", "/system/location"];
    let vendor = vendor.to_ascii_lowercase();
    let mut paths: Vec<&str> = Vec::new();
    let known_vendor = if vendor.contains("tachyon") {
        paths.extend(TACHYON);
        true
    } else if vendor.contains("cambium") || vendor.contains("epmp") {
        paths.extend(CAMBIUM);
        true
    } else if vendor.contains("ubiquiti") || vendor.contains("wave") {
        paths.extend(UBIQUITI);
        true
    } else {
        false
    };
    if !known_vendor {
        paths.extend(TACHYON);
        paths.extend(CAMBIUM);
        paths.extend(UBIQUITI);
    }
    for path in paths {
        for candidate in [
            config.pointer(path),
            config.pointer(&format!("/native{path}")),
        ] {
            if let Some(raw) = candidate.and_then(Value::as_str) {
                let cleaned: String = raw
                    .chars()
                    .filter(|ch| !ch.is_control())
                    .take(120)
                    .collect::<String>()
                    .trim_end()
                    .trim()
                    .to_string();
                if !cleaned.is_empty() {
                    return Some(cleaned);
                }
            }
        }
    }
    None
}

const NATIVE_SECRET_MARKERS: &str = "password|passphrase|passwd|pwd|psk|wpakey|wpa2key|wpa3key|\
saekey|eapkey|wepkey|encryptionkey|presharedkey|sharedkey|authkey|privkey|privatekey|httpskey|\
tlskey|sslkey|serverkey|clientkey|sshkey|authorizedkey|apikey|radiuskey|community|token|secret|\
credential|webhook";
const NATIVE_KEY_SEGMENTS: &str = "security|wireless|auth|aaa|users|snmp|ssh|radius|wireguard|https|httpd|tls|ssl|uisp|unms|cloud";

fn is_native_secret_field(path: &str, name: &str) -> bool {
    let normalized: String = name
        .chars()
        .filter(char::is_ascii_alphanumeric)
        .map(|ch| ch.to_ascii_lowercase())
        .collect();
    let lower_path = path.to_ascii_lowercase();
    if NATIVE_SECRET_MARKERS
        .split('|')
        .any(|marker| normalized.contains(marker))
        || (lower_path.contains("ssh") && lower_path.contains("key"))
        || ((normalized == "uri"
            || name
                .rsplit_once('.')
                .is_some_and(|(_, leaf)| leaf.eq_ignore_ascii_case("uri")))
            && (lower_path.contains("unms") || lower_path.contains("uisp")))
    {
        return true;
    }
    let key_leaf = normalized == "key"
        || name
            .rsplit_once('.')
            .is_some_and(|(_, leaf)| leaf.eq_ignore_ascii_case("key"));
    key_leaf
        && NATIVE_KEY_SEGMENTS
            .split('|')
            .any(|segment| lower_path.contains(segment))
}

fn looks_like_secret_value(value: &Value) -> bool {
    let Some(text) = value.as_str() else {
        return false;
    };
    if text.contains("-----BEGIN ") && text.contains("PRIVATE KEY-----") {
        return true;
    }
    text.split_once("://").is_some_and(|(_, rest)| {
        let authority = rest.split(['/', '?', '#']).next().unwrap_or("");
        authority.contains('@')
    })
}

fn scrub_native(
    value: &Value,
    device: i64,
    key: &[u8; 32],
    path: &str,
    tags: &mut BTreeMap<String, [u8; 32]>,
) -> Result<Value, SnapshotError> {
    match value {
        Value::Object(fields) => {
            let mut clean = Map::new();
            for (name, value) in fields {
                let field_path = format!("{path}/{name}");
                if is_native_secret_field(&field_path, name) || looks_like_secret_value(value) {
                    tags.insert(
                        field_path,
                        redact(value, device, &format!("{path}/{name}"), key)?,
                    );
                    clean.insert(name.clone(), Value::String(MARKER.into()));
                } else {
                    clean.insert(
                        name.clone(),
                        scrub_native(value, device, key, &field_path, tags)?,
                    );
                }
            }
            Ok(Value::Object(clean))
        }
        Value::Array(values) => values
            .iter()
            .enumerate()
            .map(|(index, value)| {
                let item_path = format!("{path}/{index}");
                if looks_like_secret_value(value) {
                    tags.insert(item_path.clone(), redact(value, device, &item_path, key)?);
                    Ok(Value::String(MARKER.into()))
                } else {
                    scrub_native(value, device, key, &item_path, tags)
                }
            })
            .collect::<Result<Vec<_>, _>>()
            .map(Value::Array),
        value => Ok(value.clone()),
    }
}

fn scrub_system(
    system: &Value,
    device: i64,
    key: &[u8; 32],
    tags: &mut BTreeMap<String, [u8; 32]>,
) -> Result<Value, SnapshotError> {
    let users = system
        .get("users")
        .and_then(Value::as_array)
        .filter(|users| !users.is_empty())
        .ok_or(SnapshotError::Unsupported)?;
    let mut clean = Vec::with_capacity(users.len());
    for (index, user) in users.iter().enumerate() {
        let username = user
            .get("username")
            .and_then(Value::as_str)
            .filter(|name| !name.is_empty())
            .ok_or(SnapshotError::Unsupported)?;
        let mut entry = serde_json::json!({"username": username});
        copy_fields(user, &mut entry, &["level"], Value::is_u64)?;
        copy_fields(
            user,
            &mut entry,
            &["enabled", "first_login"],
            Value::is_boolean,
        )?;
        copy_fields(user, &mut entry, &["type"], |value| {
            matches!(value.as_str(), Some("admin" | "read-only"))
        })?;
        for field in ["password", "password_hash", "authorized_keys", "ssh_key"] {
            if let Some(value) = user.get(field) {
                if matches!(field, "password" | "password_hash") && !value.is_string() {
                    return Err(SnapshotError::Unsupported);
                }
                let path = format!("/system/users/{index}/{field}");
                let tag = redact(value, device, &path, key)?;
                tags.insert(path, tag);
                entry[field] = Value::String(MARKER.into());
            }
        }
        clean.push(entry);
    }
    let mut config = serde_json::json!({"users": clean});
    copy_fields(system, &mut config, &["name", "location"], Value::is_string)?;
    Ok(config)
}

/// Keep a value only when it passes the standards schema for `field`.
fn standard_value(field: &str, value: &Value) -> bool {
    let mut fields = Map::new();
    fields.insert(field.into(), value.clone());
    crate::auth::standards::capability::schema::Draft::standard(&Value::Object(fields)).is_ok()
}

fn scrub_remote_syslog(remote: &Value) -> Option<Value> {
    let remote = remote.as_object()?;
    let mut clean = Map::new();
    if let Some(enabled) = remote.get("enabled").and_then(Value::as_bool) {
        clean.insert("enabled".into(), Value::Bool(enabled));
    }
    if let Some(server) = remote
        .get("server")
        .filter(|value| standard_value("syslog", value))
    {
        clean.insert("server".into(), server.clone());
    }
    (!clean.is_empty()).then_some(Value::Object(clean))
}

/// Keep the timezone selection. Drop the clock reading and invalid zones.
fn scrub_time(time: &Value) -> Option<Value> {
    let time = time.as_object()?;
    let mut clean = Map::new();
    if let Some(advanced) = time.get("use_adv_tz").and_then(Value::as_bool) {
        clean.insert("use_adv_tz".into(), Value::Bool(advanced));
    }
    for field in ["timezonename", "adv_tz"] {
        if let Some(zone) = time
            .get(field)
            .filter(|value| standard_value("timezone", value))
        {
            clean.insert(field.into(), zone.clone());
        }
    }
    (!clean.is_empty()).then_some(Value::Object(clean))
}

fn scrub_snmp(snmp: &Value) -> Result<Value, SnapshotError> {
    let enabled = snmp
        .get("enabled")
        .and_then(Value::as_bool)
        .ok_or(SnapshotError::Unsupported)?;
    let mut config = serde_json::json!({"enabled": enabled});
    copy_fields(snmp, &mut config, &["location"], Value::is_string)?;
    copy_fields(
        snmp,
        &mut config,
        &[
            "use_hw_uptime",
            "v2_ro_enabled",
            "v2_rw_enabled",
            "v3_ro_enabled",
            "v3_rw_enabled",
        ],
        Value::is_boolean,
    )?;
    for version in ["v2", "v3"] {
        if let Some(group) = snmp.get(version) {
            config[version] = scrub_snmp_version(group, version)?;
        }
    }
    Ok(config)
}

fn scrub_snmp_version(group: &Value, version: &str) -> Result<Value, SnapshotError> {
    let group = group.as_object().ok_or(SnapshotError::Unsupported)?;
    let mut config = serde_json::json!({});
    for access in ["ro", "rw"] {
        if let Some(profile) = group.get(access) {
            if !profile.is_object() {
                return Err(SnapshotError::Unsupported);
            }
            let mut clean = serde_json::json!({});
            copy_fields(profile, &mut clean, &["enabled"], Value::is_boolean)?;
            if version == "v3" {
                copy_fields(profile, &mut clean, &["user"], Value::is_string)?;
            }
            config[access] = clean;
        }
    }
    Ok(config)
}

fn copy_fields(
    source: &Value,
    destination: &mut Value,
    fields: &[&str],
    valid: fn(&Value) -> bool,
) -> Result<(), SnapshotError> {
    for &field in fields {
        if let Some(value) = source.get(field) {
            if !valid(value) {
                return Err(SnapshotError::Unsupported);
            }
            destination[field] = value.clone();
        }
    }
    Ok(())
}

fn scrub_network(source: &Value) -> Result<Value, SnapshotError> {
    let wan = source
        .pointer("/network/zones/wan")
        .and_then(Value::as_object)
        .ok_or(SnapshotError::Unsupported)?;
    if source.pointer("/ethernet/ports").is_some() {
        return scrub_switch_network(wan);
    }
    let management = wan
        .get("management")
        .and_then(Value::as_object)
        .ok_or(SnapshotError::Unsupported)?;
    let ip = management
        .get("ip")
        .and_then(Value::as_object)
        .ok_or(SnapshotError::Unsupported)?;
    if !matches!(
        wan.get("mode").and_then(Value::as_str),
        Some("dhcp" | "static")
    ) || !matches!(
        management.get("proto").and_then(Value::as_str),
        Some("802.1q" | "802.1ad")
    ) || management
        .get("use_zone_ip")
        .and_then(Value::as_bool)
        .is_none()
        || management
            .get("vlan")
            .and_then(Value::as_u64)
            .is_none_or(|vlan| vlan > 4094)
        || ip.get("enabled").and_then(Value::as_bool).is_none()
    {
        return Err(SnapshotError::Unsupported);
    }
    let needs_address = ip.get("enabled").and_then(Value::as_bool) == Some(true);
    match ip.get("ipaddr").and_then(Value::as_str) {
        Some(address) if address.parse::<IpAddr>().is_ok() => {}
        Some("") | None if !needs_address && ip.get("ipaddr").is_none_or(Value::is_string) => {}
        _ => return Err(SnapshotError::Unsupported),
    }
    let mut config = serde_json::json!({"network":{"zones":{"wan":{
        "mode": wan["mode"], "management": {
            "proto": management["proto"], "use_zone_ip": management["use_zone_ip"],
            "vlan": management["vlan"], "ip": {"enabled": ip["enabled"]},
        }
    }}}});
    if let Some(mac) = wan.get("macaddr").and_then(Value::as_str)
        && mac.len() == 17
        && mac
            .split(':')
            .all(|part| part.len() == 2 && part.bytes().all(|byte| byte.is_ascii_hexdigit()))
    {
        config["network"]["zones"]["wan"]["macaddr"] = Value::String(mac.into());
    }
    if let Some(address) = ip.get("ipaddr") {
        config["network"]["zones"]["wan"]["management"]["ip"]["ipaddr"] = address.clone();
    }
    Ok(config)
}

/// TNS-100 switches keep the WAN address on the zone and the management VLAN
/// without a tag protocol. Keep only those fields.
fn scrub_switch_network(wan: &Map<String, Value>) -> Result<Value, SnapshotError> {
    let management = wan
        .get("management")
        .and_then(Value::as_object)
        .ok_or(SnapshotError::Unsupported)?;
    let ip = wan
        .get("ip")
        .and_then(Value::as_object)
        .ok_or(SnapshotError::Unsupported)?;
    let enabled = ip.get("enabled").and_then(Value::as_bool);
    if !matches!(
        wan.get("mode").and_then(Value::as_str),
        Some("dhcp" | "static")
    ) || management.get("enabled").and_then(Value::as_bool).is_none()
        || management
            .get("use_zone_ip")
            .and_then(Value::as_bool)
            .is_none()
        || management
            .get("vlan")
            .and_then(Value::as_u64)
            .is_none_or(|vlan| vlan > 4094)
        || enabled.is_none()
    {
        return Err(SnapshotError::Unsupported);
    }
    let mut clean_ip = serde_json::json!({"enabled": ip["enabled"]});
    match ip.get("ipaddr").and_then(Value::as_str) {
        Some(address) if address.parse::<IpAddr>().is_ok() => {
            clean_ip["ipaddr"] = Value::String(address.into());
        }
        Some("") | None
            if enabled == Some(false) && ip.get("ipaddr").is_none_or(Value::is_string) => {}
        _ => return Err(SnapshotError::Unsupported),
    }
    if let Some(prefix) = ip.get("prefix") {
        if prefix.as_u64().is_none_or(|prefix| prefix > 128) {
            return Err(SnapshotError::Unsupported);
        }
        clean_ip["prefix"] = prefix.clone();
    }
    Ok(serde_json::json!({"network":{"zones":{"wan":{
        "mode": wan["mode"], "ip": clean_ip, "management": {
            "enabled": management["enabled"], "use_zone_ip": management["use_zone_ip"],
            "vlan": management["vlan"],
        }
    }}}}))
}

fn redact(
    value: &Value,
    device: i64,
    path: &str,
    key: &[u8; 32],
) -> Result<[u8; 32], SnapshotError> {
    let bytes = Zeroizing::new(serde_json::to_vec(value).map_err(|_| SnapshotError::Unsupported)?);
    Ok(bind_tag(key, device, path, &bytes))
}

fn bind_tag(key: &[u8; 32], device: i64, path: &str, bytes: &[u8]) -> [u8; 32] {
    let pad = |constant| {
        let mut pad = Zeroizing::new([constant; 64]);
        for (byte, key_byte) in pad.iter_mut().zip(key) {
            *byte ^= key_byte;
        }
        pad
    };
    let inner = Sha256::new()
        .chain_update(pad(0x36).as_ref())
        .chain_update(device.to_be_bytes())
        .chain_update(path)
        .chain_update([0])
        .chain_update(bytes)
        .finalize();
    Sha256::new()
        .chain_update(pad(0x5c).as_ref())
        .chain_update(inner)
        .finalize()
        .into()
}

#[cfg(test)]
mod tests {
    use super::{MARKER, extract_snmp_location, hostname, scrub};
    use serde_json::{Map, Value, json};

    #[test]
    fn wave_nano_native_fixtures_scrub_and_preserve_configuration() {
        for bytes in [
            include_bytes!("../devices/ubiquiti/fixtures/nano-4.1.1.json").as_slice(),
            include_bytes!("../devices/ubiquiti/fixtures/nano-4.1.2.json").as_slice(),
        ] {
            let export = crate::snapshots::native_export("ubiquiti", bytes).unwrap();
            let payload = scrub(export, 1, &[7; 32]).unwrap();
            assert!(payload.private_export.is_none());
            let mut expected: Value = serde_json::from_slice(bytes).unwrap();
            assert_eq!(expected["system"]["hostname"], "fixture-radio");
            for index in 0..2 {
                let interface = &mut expected["wireless"]["interfaces"][index];
                assert_eq!(interface["apMode"], false);
                assert_eq!(interface["ssid"], "fixture-network");
                assert_eq!(interface["encryption"]["passphrase"], "REDACTED");
                interface["encryption"]["passphrase"] = json!(MARKER);
            }
            assert_eq!(payload.config["native"], expected);
            assert_eq!(payload.tags.len(), 2);
        }
    }

    #[test]
    fn hostname_uses_only_the_radio_name_for_the_reported_vendor() {
        let config = json!({"native": {
            "systemConfigDeviceName": " East AP ",
            "snmpSystemName": "tower",
            "system": {"hostname": "wave-ap"}
        }});
        assert_eq!(hostname("Cambium", &config).as_deref(), Some("East AP"));
        assert_eq!(hostname("ubiquiti", &config).as_deref(), Some("wave-ap"));
        assert_eq!(hostname("unknown", &config), None);
        assert_eq!(hostname("tachyon", &json!({"system":{"name":"  "}})), None);
    }

    #[test]
    fn extracts_snmp_location_per_vendor_with_fallbacks() {
        assert_eq!(
            extract_snmp_location(
                "tachyon",
                &json!({"services": {"snmp": {"location": "  Radio Tower TX "}}})
            ),
            Some("Radio Tower TX".into())
        );
        assert_eq!(
            extract_snmp_location(
                "Tachyon",
                &json!({"services": {"snmp": {}}, "system": {"location": "System Loc"}})
            ),
            Some("System Loc".into())
        );
        assert_eq!(
            extract_snmp_location("tachyon", &json!({"general": {"location": "General Loc"}})),
            Some("General Loc".into())
        );
        assert_eq!(
            extract_snmp_location(
                "cambium",
                &json!({"vendor": "cambium", "native": {"snmpSystemLocation": "Cambium Site"}})
            ),
            Some("Cambium Site".into())
        );
        assert_eq!(
            extract_snmp_location(
                "Cambium ePMP",
                &json!({"native": {"sysLocation": "EPMP Site"}})
            ),
            Some("EPMP Site".into())
        );
        assert_eq!(
            extract_snmp_location(
                "ubiquiti",
                &json!({"services": {"snmpAgent": {"location": "Wave Site"}}})
            ),
            Some("Wave Site".into())
        );
        assert_eq!(
            extract_snmp_location(
                "ubiquiti",
                &json!({"vendor": "ubiquiti", "native": {"services": {"snmpAgent": {"location": "Native Wave"}}}})
            ),
            Some("Native Wave".into())
        );
        // Known vendors check only their own paths.
        assert_eq!(
            extract_snmp_location(
                "cambium",
                &json!({"services": {"snmp": {"location": "Wrong Vendor Loc"}}})
            ),
            None
        );
        assert_eq!(
            extract_snmp_location(
                "tachyon",
                &json!({"native": {"snmpSystemLocation": "Wrong Vendor Loc"}})
            ),
            None
        );
        // The `unknown` vendor case tries every known path.
        assert_eq!(
            extract_snmp_location(
                "unknown",
                &json!({"native": {"sysLocation": "Fallback Loc"}})
            ),
            Some("Fallback Loc".into())
        );
        assert_eq!(extract_snmp_location("tachyon", &json!({})), None);
        assert_eq!(
            extract_snmp_location(
                "tachyon",
                &json!({"services": {"snmp": {"location": "   "}}})
            ),
            None
        );
        assert_eq!(
            extract_snmp_location("tachyon", &json!({"services": {"snmp": {"location": 7}}})),
            None
        );
    }

    #[test]
    fn snmp_location_strips_control_chars_and_caps_at_120_chars() {
        assert_eq!(
            extract_snmp_location(
                "tachyon",
                &json!({"services": {"snmp": {"location": "\u{1}Tower\u{7f}\nTX\u{85} "}}})
            ),
            Some("TowerTX".into())
        );
        assert_eq!(
            extract_snmp_location(
                "tachyon",
                &json!({"services": {"snmp": {"location": "\u{0}\u{1f}\u{7f}"}}})
            ),
            None
        );
        let long = format!("{} {}", "a".repeat(119), "b".repeat(50));
        assert_eq!(
            extract_snmp_location(
                "tachyon",
                &json!({"services": {"snmp": {"location": long}}})
            ),
            Some("a".repeat(119))
        );
        let capped = extract_snmp_location(
            "tachyon",
            &json!({"services": {"snmp": {"location": "x".repeat(200)}}}),
        )
        .unwrap();
        assert_eq!(capped.chars().count(), 120);
    }

    #[test]
    fn ubiquiti_system_location_extracts_and_snmp_agent_takes_precedence() {
        // Real Wave firmware reports `system.location` and has no `services`.
        assert_eq!(
            extract_snmp_location(
                "ubiquiti",
                &json!({"system": {"location": "Wave System Site"}})
            ),
            Some("Wave System Site".into())
        );
        assert_eq!(
            extract_snmp_location(
                "Wave-AP-Micro",
                &json!({"vendor": "ubiquiti", "native": {"system": {"location": "Native System Site"}}})
            ),
            Some("Native System Site".into())
        );
        // `services.snmpAgent.location` still wins when both exist.
        assert_eq!(
            extract_snmp_location(
                "ubiquiti",
                &json!({
                    "services": {"snmpAgent": {"location": "SNMP Agent Site"}},
                    "system": {"location": "System Site"}
                })
            ),
            Some("SNMP Agent Site".into())
        );
        assert_eq!(
            extract_snmp_location(
                "ubiquiti",
                &json!({"native": {
                    "services": {"snmpAgent": {"location": "Native SNMP Site"}},
                    "system": {"location": "Native System Site"}
                }})
            ),
            Some("Native SNMP Site".into())
        );
        // A native-wrapped Ubiquiti snapshot scrubbed through `scrub` keeps
        // `system.location` readable for automatic Site assignment.
        let export = Map::from_iter([
            ("_manager_vendor".into(), Value::String("ubiquiti".into())),
            (
                "native".into(),
                json!({"system": {"hostname": "wave", "location": "Scrubbed Wave Site"}}),
            ),
        ]);
        let payload = scrub(export, 1, &[7; 32]).unwrap();
        assert_eq!(
            extract_snmp_location("ubiquiti", &payload.config),
            Some("Scrubbed Wave Site".into())
        );
    }

    #[test]
    fn native_scrub_preserves_snmp_location_fields() {
        let export = crate::snapshots::native_export(
            "cambium",
            br#"{"success":1,"device_props":{"snmpSystemLocation":"Cambium Site","password":"x"}}"#,
        )
        .unwrap();
        let payload = scrub(export, 1, &[7; 32]).unwrap();
        assert_eq!(
            payload.config["native"]["snmpSystemLocation"],
            "Cambium Site"
        );
        assert_eq!(
            extract_snmp_location("cambium", &payload.config),
            Some("Cambium Site".into())
        );
    }

    #[test]
    fn cambium_and_wave_native_exports_redact_secrets() {
        for vendor in ["cambium", "ubiquiti"] {
            let export = Map::from_iter([
                ("_manager_vendor".into(), Value::String(vendor.into())),
                (
                    "native".into(),
                    json!({
                        "system": {"username": "admin", "password": "secret-value"},
                        "wireless": {
                            "passphrase": "wifi-passphrase",
                            "psk": "wifi-psk",
                            "wpaKey": "wifi-wpa-key",
                            "wirelessInterfaceEncryptionKey": "epmp-enc-key",
                            "interfaces": [{"security": {"key": "wave-sec-key"}}],
                            "ssid": "public-ssid"
                        }
                    }),
                ),
            ]);
            let payload = scrub(export, 1, &[7; 32]);
            assert!(payload.is_ok());
            if let Ok(payload) = payload {
                let native = &payload.config["native"];
                assert_eq!(native["system"]["password"], "[redacted]");
                assert_eq!(native["wireless"]["passphrase"], "[redacted]");
                assert_eq!(native["wireless"]["psk"], "[redacted]");
                assert_eq!(native["wireless"]["wpaKey"], "[redacted]");
                assert_eq!(
                    native["wireless"]["wirelessInterfaceEncryptionKey"],
                    "[redacted]"
                );
                assert_eq!(
                    native["wireless"]["interfaces"][0]["security"]["key"],
                    "[redacted]"
                );
                assert_eq!(native["wireless"]["ssid"], "public-ssid");
                assert_eq!(payload.tags.len(), 6);
            }
        }
    }

    const SWITCH_CONFIG: &str = include_str!("../../../tests/fixtures/tachyon/switch_config.json");

    fn switch_export() -> Map<String, Value> {
        serde_json::from_str(SWITCH_CONFIG).unwrap()
    }

    #[test]
    fn tns100_switch_config_scrubs_every_secret_and_keeps_location() {
        // The fixture holds 15 synthetic secrets in users, auth, SNMP, traps,
        // cloud, and SSH. None may survive.
        assert_eq!(SWITCH_CONFIG.matches("SYNTHETIC-SECRET").count(), 15);
        let payload = scrub(switch_export(), 1, &[7; 32]).unwrap();
        let stored = serde_json::to_string(&payload.config).unwrap();
        assert!(!stored.contains("SYNTHETIC-SECRET"), "{stored}");
        let config = &payload.config;
        for user in config["system"]["users"].as_array().unwrap() {
            assert_eq!(user["password"], "[redacted]");
        }
        assert_eq!(config["system"]["users"].as_array().unwrap().len(), 5);
        let snmp = &config["services"]["snmp"];
        assert_eq!(snmp["v2"]["ro"]["community"], "[redacted]");
        assert_eq!(snmp["v2"]["rw"]["community"], "[redacted]");
        assert_eq!(snmp["v3"]["ro"]["password"], "[redacted]");
        assert_eq!(snmp["v3"]["rw"]["password"], "[redacted]");
        assert_eq!(payload.tags.len(), 9);
        for dropped in ["auth", "description"] {
            assert!(config["system"].get(dropped).is_none(), "{dropped}");
        }
        assert_eq!(
            config["system"]["time"],
            json!({"adv_tz": "PST8PDT,M3.2.0,M11.1.0", "timezonename": "America/Los_Angeles",
                   "use_adv_tz": false})
        );
        for dropped in ["cloud", "snmp_traps", "ssh", "http", "prometheus"] {
            assert!(config["services"].get(dropped).is_none(), "{dropped}");
        }
        assert!(config.get("ethernet").is_none());
        assert_eq!(
            config["network"]["zones"]["wan"],
            json!({"mode": "static",
                   "ip": {"enabled": true, "ipaddr": "192.0.2.3", "prefix": 24},
                   "management": {"enabled": true, "use_zone_ip": true, "vlan": 12},
                   "dns": ["192.0.2.53", "198.51.100.53"],
                   "dhcp": {"custom_dns": false}})
        );
        assert_eq!(config["services"]["ntp"]["servers"], json!(["192.0.2.123"]));
        assert_eq!(
            config["services"]["remote_syslog"],
            json!({"enabled": true, "server": "192.0.2.28"})
        );
        assert_eq!(
            extract_snmp_location("tachyon", config).as_deref(),
            Some("Fixture Tower")
        );
        assert_eq!(
            hostname("tachyon", config).as_deref(),
            Some("fixture-switch-name")
        );
    }

    #[test]
    fn tns100_switch_config_with_unknown_network_shape_fails_closed() {
        for (path, value) in [
            ("/network/zones/wan/management/vlan", json!(5000)),
            ("/network/zones/wan/management/enabled", json!("yes")),
            ("/network/zones/wan/ip/ipaddr", json!("not-an-ip")),
            ("/network/zones/wan/ip/prefix", json!(200)),
            ("/network/zones/wan/mode", json!("pppoe")),
            ("/network/zones/wan/ip", json!(null)),
        ] {
            let mut export = Value::Object(switch_export());
            *export.pointer_mut(path).unwrap() = value;
            let Value::Object(export) = export else {
                unreachable!()
            };
            assert!(
                matches!(
                    scrub(export, 1, &[7; 32]),
                    Err(crate::snapshots::SnapshotError::Unsupported)
                ),
                "{path}"
            );
        }
    }

    #[test]
    fn tachyon_remote_syslog_keeps_only_validated_enabled_and_server() {
        let mut export = Value::Object(switch_export());
        export["services"]["remote_syslog"] = json!({
            "enabled": true,
            "server": "log.example",
            "prefix": "SYNTHETIC-SECRET-syslog-prefix",
            "port": 514,
            "proto": "udp",
            "mode": "remote"
        });
        let Value::Object(map) = export else {
            unreachable!()
        };
        let payload = scrub(map, 1, &[7; 32]).unwrap();
        assert_eq!(
            payload.config["services"]["remote_syslog"],
            json!({"enabled": true, "server": "log.example"})
        );
        assert!(
            !serde_json::to_string(&payload.config)
                .unwrap()
                .contains("SYNTHETIC-SECRET")
        );

        let mut blank = Value::Object(switch_export());
        blank["services"]["remote_syslog"] = json!({"enabled": false, "server": ""});
        let Value::Object(map) = blank else {
            unreachable!()
        };
        let payload = scrub(map, 1, &[7; 32]).unwrap();
        assert_eq!(
            payload.config["services"]["remote_syslog"],
            json!({"enabled": false})
        );

        let mut invalid = Value::Object(switch_export());
        invalid["services"]["remote_syslog"] =
            json!({"enabled": true, "server": "bad host! secret"});
        let Value::Object(map) = invalid else {
            unreachable!()
        };
        let payload = scrub(map, 1, &[7; 32]).unwrap();
        assert_eq!(
            payload.config["services"]["remote_syslog"],
            json!({"enabled": true})
        );
    }

    #[test]
    fn tachyon_time_and_dns_keep_only_validated_values() {
        let mut export = Value::Object(switch_export());
        export["system"]["time"] = json!({
            "adv_tz": "bad zone; SYNTHETIC-SECRET",
            "time": "2025-01-01 00:00:00",
            "timezonename": "America/Chicago",
            "use_adv_tz": "yes"
        });
        export["network"]["zones"]["wan"]["dns"] = json!(["192.0.2.53", "not-an-ip"]);
        export["network"]["zones"]["wan"]["dhcp"]["custom_dns"] = json!("true");
        let Value::Object(map) = export else {
            unreachable!()
        };
        let payload = scrub(map, 1, &[7; 32]).unwrap();
        let config = &payload.config;
        assert_eq!(
            config["system"]["time"],
            json!({"timezonename": "America/Chicago"})
        );
        let wan = &config["network"]["zones"]["wan"];
        assert!(wan.get("dns").is_none());
        assert!(wan.get("dhcp").is_none());
        assert!(
            !serde_json::to_string(config)
                .unwrap()
                .contains("SYNTHETIC-SECRET")
        );
    }

    #[test]
    fn native_scrub_redacts_vendor_secret_keys_and_embedded_secret_values() {
        let input = json!({
            "httpd.https.key": "SYNTHETIC-SECRET-https-key",
            "sshd.auth.key.1.value": "SYNTHETIC-SECRET-ssh-key",
            "unms.uri": "wss://nms.example:443+SYNTHETIC-SECRET-uisp+allowSelfSigned",
            "systemUserAdminPwd": "SYNTHETIC-SECRET-epmp-pwd",
            "httpsKey": "SYNTHETIC-SECRET-camel-key",
            "wpa3Key": "SYNTHETIC-SECRET-wpa3-key",
            "custom_cert": "-----BEGIN PRIVATE KEY-----\nSYNTHETIC-SECRET-pem\n-----END PRIVATE KEY-----",
            "upstream": "https://user:SYNTHETIC-SECRET-pass@mirror.example/file",
            "system.hostname": "tower-ap-1"
        });
        let mut tags = std::collections::BTreeMap::new();
        let cleaned = super::scrub_native(&input, 7, &[9; 32], "", &mut tags).unwrap();
        let serialized = serde_json::to_string(&cleaned).unwrap();
        assert!(!serialized.contains("SYNTHETIC-SECRET"), "{serialized}");
        assert_eq!(cleaned["system.hostname"], "tower-ap-1");
        for field in [
            "httpd.https.key",
            "sshd.auth.key.1.value",
            "unms.uri",
            "systemUserAdminPwd",
            "httpsKey",
            "wpa3Key",
            "custom_cert",
            "upstream",
        ] {
            assert_eq!(cleaned[field], super::MARKER, "{field}");
        }
    }
}
