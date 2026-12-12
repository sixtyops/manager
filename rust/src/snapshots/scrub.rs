use std::{collections::BTreeMap, net::IpAddr};

use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use sha2::{Digest, Sha256};
use zeroize::Zeroizing;

use super::SnapshotError;

const MARKER: &str = "[redacted]";

#[derive(Deserialize, Serialize, PartialEq)]
pub(super) struct Payload {
    pub(super) config: Value,
    pub(super) tags: BTreeMap<String, [u8; 32]>,
}

/// AP and CPE exports use the same structure. Require WAN management, a
/// nonempty account list, and an SNMP block with an enable flag. SNMP version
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
            config: serde_json::json!({"vendor": vendor, "native": config}),
            tags,
        });
    }
    if export.contains_key("statusCode") {
        return Err(SnapshotError::Unsupported);
    }
    let source = Value::Object(export);
    let mut config = scrub_network(&source)?;

    let mut tags = BTreeMap::new();
    config["system"] = scrub_system(&source["system"], device, key, &mut tags)?;
    config["services"]["snmp"] = scrub_snmp(&source["services"]["snmp"])?;
    if let Some(server) = source.pointer(crate::tachyon::NTP_SERVER).filter(|value| {
        crate::auth::standards::capability::schema::Draft::standard(
            &serde_json::json!({"ntp": value}),
        )
        .is_ok()
    }) {
        config["services"]["ntp"] = serde_json::json!({"servers": [server]});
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
    Ok(Payload { config, tags })
}

fn is_native_secret_field(path: &str, name: &str) -> bool {
    let normalized: String = name
        .chars()
        .filter(char::is_ascii_alphanumeric)
        .map(|ch| ch.to_ascii_lowercase())
        .collect();
    if [
        "password",
        "passphrase",
        "passwd",
        "psk",
        "wpakey",
        "wpa2key",
        "wepkey",
        "encryptionkey",
        "presharedkey",
        "sharedkey",
        "authkey",
        "privkey",
        "privatekey",
        "sshkey",
        "authorizedkeys",
        "apikey",
        "radiuskey",
        "community",
        "token",
        "secret",
    ]
    .iter()
    .any(|marker| normalized.contains(marker))
    {
        return true;
    }
    if normalized == "key" {
        let lower_path = path.to_ascii_lowercase();
        return [
            "security",
            "wireless",
            "auth",
            "snmp",
            "ssh",
            "radius",
            "wireguard",
        ]
        .iter()
        .any(|segment| lower_path.contains(segment));
    }
    false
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
                if is_native_secret_field(&field_path, name) {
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
                scrub_native(value, device, key, &format!("{path}/{index}"), tags)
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
    copy_fields(system, &mut config, &["name"], Value::is_string)?;
    Ok(config)
}

fn scrub_snmp(snmp: &Value) -> Result<Value, SnapshotError> {
    let enabled = snmp
        .get("enabled")
        .and_then(Value::as_bool)
        .ok_or(SnapshotError::Unsupported)?;
    let mut config = serde_json::json!({"enabled": enabled});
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
    use super::scrub;
    use serde_json::{Map, Value, json};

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
}
