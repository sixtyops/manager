//! Accept only the three fields selected by the CHR bench reader.

use serde_json::{Map, Value, json};

use super::SnapshotError;

pub(super) const VENDOR: &str = "mikrotik";

pub(crate) fn chr_proof(export: &Map<String, Value>) -> Result<Value, SnapshotError> {
    let invalid = || SnapshotError::Unsupported;
    let vendor = export
        .get("_manager_vendor")
        .and_then(Value::as_str)
        .ok_or_else(invalid)?;
    if export.len() != 2 || !vendor.eq_ignore_ascii_case(VENDOR) {
        return Err(invalid());
    }
    let native = export
        .get("native")
        .and_then(Value::as_object)
        .ok_or_else(invalid)?;
    let snmp = native
        .get("snmp")
        .and_then(Value::as_object)
        .ok_or_else(invalid)?;
    let ip = native
        .get("ip")
        .and_then(Value::as_object)
        .ok_or_else(invalid)?;
    if native.len() != 2 || snmp.len() != 2 || ip.len() != 1 {
        return Err(invalid());
    }
    let enabled = snmp
        .get("enabled")
        .and_then(Value::as_bool)
        .ok_or_else(invalid)?;
    let location = snmp
        .get("location")
        .and_then(Value::as_str)
        .and_then(crate::mikrotik::chr_location)
        .ok_or_else(invalid)?;
    let forward = ip
        .get("ip-forward")
        .and_then(Value::as_bool)
        .ok_or_else(invalid)?;
    Ok(json!({
        "vendor": VENDOR,
        "native": {
            "snmp": {"enabled": enabled, "location": location},
            "ip": {"ip-forward": forward}
        }
    }))
}

pub(super) fn location(config: &Value) -> Option<String> {
    let source = match (config.get("native"), config.get("snmp")) {
        (Some(native), None) => native,
        (None, Some(_)) => config,
        _ => return None,
    };
    let raw = source.pointer("/snmp/location")?.as_str()?;
    crate::mikrotik::chr_location(raw).map(str::to_owned)
}
