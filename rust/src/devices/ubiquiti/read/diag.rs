//! Secret-free structural summaries for Wave read failures.
//!
//! Summaries contain only allowlisted JSON object key names, array
//! lengths, and non-secret value type names. They never contain device
//! string values, numbers, device-supplied keys, or any other payload
//! data. Non-allowlisted keys appear only as a `+other:<count>` suffix.
//! Safe to emit on error paths only.

use std::fmt::Write as _;

use serde_json::{Map, Value};

/// Known Ubiquiti Wave API and UISP JSON field names, strictly sorted.
///
/// Only these static names may appear in a summary. A device-supplied
/// key is never copied into output, even when it matches: the static
/// entry above is emitted instead. Every field the Wave reader checks
/// (`public/device`, `user/login`, `device`, `config/export`) is listed.
const ALLOWED_KEYS: &[&str] = &[
    "accessPoint",
    "addresses",
    "airmax",
    "ap",
    "apMode",
    "board",
    "capabilities",
    "cfg",
    "channel",
    "cidr",
    "clients",
    "common",
    "config",
    "connected",
    "cookie",
    "data",
    "device",
    "deviceRole",
    "distance",
    "enabled",
    "error",
    "family",
    "features",
    "firmware",
    "firmwareVersion",
    "frequency",
    "gps",
    "hardware",
    "host",
    "hostname",
    "id",
    "identification",
    "interface",
    "interfaces",
    "ip",
    "ipAddress",
    "ipAddresses",
    "ipv4",
    "ipv6",
    "lastIp",
    "link",
    "links",
    "location",
    "mac",
    "macAddress",
    "message",
    "mgmtVLAN",
    "mode",
    "model",
    "mustChangePassword",
    "name",
    "network",
    "operatingMode",
    "operationMode",
    "overview",
    "passwordChangeRequired",
    "peers",
    "platform",
    "product",
    "ptmp",
    "ptp",
    "ptpMode",
    "radio",
    "remote",
    "result",
    "role",
    "rssi",
    "serial",
    "serialNumber",
    "services",
    "signal",
    "snmp",
    "snmpAgent",
    "ssid",
    "sta",
    "station",
    "stationList",
    "stationMode",
    "stations",
    "statistics",
    "stats",
    "status",
    "statusCode",
    "sysLocation",
    "system",
    "token",
    "type",
    "uptime",
    "version",
    "width",
    "wireless",
    "wirelessMode",
    "wlan",
];

/// Summarize the root of a JSON payload without reading any values.
///
/// Objects return their sorted allowlisted key names, plus a
/// `+other:<count>` suffix for non-allowlisted keys. Arrays return their
/// length and a summary of the first element. Other values return a type
/// name. Input that is not valid JSON returns `invalid_json`.
pub(super) fn json_key_summary(bytes: &[u8]) -> String {
    match serde_json::from_slice::<Value>(bytes) {
        Ok(value) => describe(&value, 0),
        Err(_) => "invalid_json".to_owned(),
    }
}

/// Summarize the value at `path` in a JSON payload without reading values.
///
/// Object steps follow key names in `path`. A missing step returns
/// `missing:<dotted-path-to-missing-step>`. The target uses the same
/// shape rules as [`json_key_summary`].
pub(super) fn nested_key_summary(bytes: &[u8], path: &[&str]) -> String {
    let Ok(mut current) = serde_json::from_slice::<Value>(bytes) else {
        return "invalid_json".to_owned();
    };
    for (index, segment) in path.iter().enumerate() {
        let Value::Object(map) = &current else {
            return "not_object".to_owned();
        };
        let Some(next) = map.get(*segment) else {
            return format!("missing:{}", path[..=index].join("."));
        };
        current = next.clone();
    }
    describe(&current, 0)
}

/// Count only safe booleans from an export: enabled interfaces, enabled AP
/// interfaces, enabled PTP interfaces, and whether the hostname is empty.
/// A missing `enabled` field counts as enabled, matching the reader default.
/// No values other than these counts are read or returned.
pub(super) fn export_interface_counts(bytes: &[u8]) -> (usize, usize, usize, bool) {
    let Ok(value) = serde_json::from_slice::<Value>(bytes) else {
        return (0, 0, 0, true);
    };
    let hostname_empty = value
        .pointer("/system/hostname")
        .and_then(Value::as_str)
        .is_none_or(|hostname| hostname.trim().is_empty());
    let mut enabled_count = 0_usize;
    let mut ap_count = 0_usize;
    let mut ptp_count = 0_usize;
    if let Some(interfaces) = value
        .pointer("/wireless/interfaces")
        .and_then(Value::as_array)
    {
        for interface in interfaces {
            let enabled = match interface.get("enabled") {
                None => true,
                Some(value) => value.as_bool().unwrap_or(false),
            };
            if enabled {
                enabled_count += 1;
                if interface.get("apMode").and_then(Value::as_bool) == Some(true) {
                    ap_count += 1;
                }
                if interface.get("ptpMode").and_then(Value::as_bool) == Some(true) {
                    ptp_count += 1;
                }
            }
        }
    }
    (enabled_count, ap_count, ptp_count, hostname_empty)
}

/// Log a rejected export with key summaries and safe boolean counts only.
pub(super) fn warn_export_rejected(bytes: &[u8], reason: &str, status: u16) {
    let (enabled_count, ap_count, ptp_count, hostname_empty) = export_interface_counts(bytes);
    tracing::warn!(
        step = "export",
        reason = reason,
        status = status,
        keys = %json_key_summary(bytes),
        detail_keys = %nested_key_summary(bytes, &["system"]),
        system_keys = %nested_key_summary(bytes, &["system"]),
        wireless_keys = %nested_key_summary(bytes, &["wireless"]),
        interfaces = %nested_key_summary(bytes, &["wireless", "interfaces"]),
        enabled_count = enabled_count,
        ap_count = ap_count,
        ptp_count = ptp_count,
        hostname_empty = hostname_empty,
        "ubiquiti.read_rejected"
    );
}

fn type_name(value: &Value) -> &'static str {
    match value {
        Value::Null => "null",
        Value::Bool(_) => "bool",
        Value::Number(_) => "num",
        Value::String(_) => "str",
        Value::Array(_) => "arr",
        Value::Object(_) => "obj",
    }
}

fn describe_object(map: &Map<String, Value>, with_types: bool) -> String {
    if map.is_empty() {
        return "empty".to_owned();
    }
    let mut allowed: Vec<(&'static str, &Value)> = Vec::new();
    let mut other_count: usize = 0;
    for (key, value) in map {
        match ALLOWED_KEYS.binary_search(&key.as_str()) {
            Ok(index) => allowed.push((ALLOWED_KEYS[index], value)),
            Err(_) => other_count += 1,
        }
    }
    allowed.sort_unstable_by_key(|(key, _value)| *key);
    let mut summary = if with_types {
        allowed
            .iter()
            .map(|(key, value)| format!("{key}:{}", type_name(value)))
            .collect::<Vec<_>>()
            .join(",")
    } else {
        allowed
            .iter()
            .map(|(key, _value)| *key)
            .collect::<Vec<_>>()
            .join(",")
    };
    if other_count > 0 {
        let _ = write!(summary, "+other:{other_count}");
    }
    summary
}

fn describe(value: &Value, depth: usize) -> String {
    match value {
        Value::Object(map) => describe_object(map, false),
        Value::Array(items) => {
            let first = match (items.first(), depth < 4) {
                (Some(first), true) => describe_first(first, depth + 1),
                (Some(first), false) => type_name(first).to_owned(),
                (None, _) => "none".to_owned(),
            };
            format!("arr[len={} first={first}]", items.len())
        }
        other => type_name(other).to_owned(),
    }
}

pub(super) fn station_summary(row: Option<&Value>) -> String {
    row.map_or_else(
        || "empty_table".to_owned(),
        |value| describe_first(value, 0),
    )
}

fn describe_first(value: &Value, depth: usize) -> String {
    match value {
        Value::Object(map) => describe_object(map, true),
        other => describe(other, depth),
    }
}

#[cfg(test)]
mod tests {
    use super::{ALLOWED_KEYS, export_interface_counts, json_key_summary, nested_key_summary};

    const SECRET: &str = "s3cr3t-value-must-not-leak";

    fn assert_secret_free(summary: &str) {
        assert!(
            !summary.contains(SECRET),
            "summary leaked a value: {summary}"
        );
        assert!(
            !summary.contains("admin"),
            "summary leaked a value: {summary}"
        );
        assert!(
            !summary.contains("192.0.2."),
            "summary leaked a value: {summary}"
        );
        assert!(
            !summary.contains("AA:BB"),
            "summary leaked a value: {summary}"
        );
    }

    #[test]
    fn station_summary_distinguishes_empty_and_rejected_without_payload_data() {
        assert_eq!(super::station_summary(None), "empty_table");
        let row = serde_json::json!({
            "mac": "AA:BB", "remote": {"ip": "192.0.2.1"}, (SECRET): "admin"
        });
        let summary = super::station_summary(Some(&row));
        assert_eq!(summary, "mac:str,remote:obj+other:1");
        assert_secret_free(&summary);
    }

    #[test]
    fn root_object_returns_sorted_allowlisted_keys_only() {
        let bytes = format!(
            r#"{{"zebra":"{SECRET}","alpha":"admin","mid":42,"addr":"192.0.2.1","mac":"AA:BB:CC"}}"#
        );
        let summary = json_key_summary(bytes.as_bytes());
        assert_eq!(summary, "mac+other:4");
        assert_secret_free(&summary);
        assert!(
            !summary.contains("zebra"),
            "summary leaked a non-allowlisted key: {summary}"
        );
        assert!(
            !summary.contains("42"),
            "summary leaked a number: {summary}"
        );
    }

    #[test]
    fn nested_object_returns_sorted_keys_only() {
        let bytes = format!(
            r#"{{"identification":{{"serial":"{SECRET}","firmware":"9.9.9","family":"wave"}}}}"#
        );
        let summary = nested_key_summary(bytes.as_bytes(), &["identification"]);
        assert_eq!(summary, "family,firmware,serial");
        assert_secret_free(&summary);
        assert!(
            !summary.contains("wave"),
            "summary leaked a value: {summary}"
        );
    }

    #[test]
    fn nested_array_reports_length_first_keys_and_types_only() {
        let bytes = format!(
            r#"{{"wireless":{{"interfaces":[{{"apMode":true,"ptpMode":false,"ssid":"{SECRET}"}}]}}}}"#
        );
        let summary = nested_key_summary(bytes.as_bytes(), &["wireless", "interfaces"]);
        assert_eq!(
            summary,
            "arr[len=1 first=apMode:bool,ptpMode:bool,ssid:str]"
        );
        assert_secret_free(&summary);
        assert!(
            !summary.contains("true"),
            "summary leaked a value: {summary}"
        );
        assert!(
            !summary.contains("false"),
            "summary leaked a value: {summary}"
        );
    }

    #[test]
    fn root_array_reports_length_and_first_element_types_only() {
        let bytes = br#"[{"b":1,"a":"x"},true]"#;
        let summary = json_key_summary(bytes);
        assert_eq!(summary, "arr[len=2 first=+other:2]");
        assert!(!summary.contains('1'), "summary leaked a value: {summary}");
    }

    #[test]
    fn missing_and_invalid_inputs_are_value_free() {
        assert_eq!(
            nested_key_summary(br#"{"a":{"b":1}}"#, &["a", "c"]),
            "missing:a.c"
        );
        assert_eq!(nested_key_summary(br#"{"a":1}"#, &["a", "b"]), "not_object");
        assert_eq!(json_key_summary(b"<html>nope</html>"), "invalid_json");
        assert_eq!(nested_key_summary(b"", &["x"]), "invalid_json");
        assert_eq!(json_key_summary(br#""scalar""#), "str");
        assert_eq!(json_key_summary(b"null"), "null");
        assert_eq!(json_key_summary(b"{}"), "empty");
        assert_eq!(json_key_summary(b"[]"), "arr[len=0 first=none]");
    }

    #[test]
    fn empty_path_summarizes_root() {
        let bytes = format!(r#"{{"token":"{SECRET}","statusCode":200}}"#);
        let summary = nested_key_summary(bytes.as_bytes(), &[]);
        assert_eq!(summary, "statusCode,token");
        assert_secret_free(&summary);
    }

    #[test]
    fn hostile_keys_never_appear_in_summary() {
        let mut map = serde_json::Map::new();
        map.insert("identification".to_owned(), serde_json::json!({}));
        map.insert(
            "mode".to_owned(),
            serde_json::Value::String("ptp".to_owned()),
        );
        map.insert(SECRET.to_owned(), serde_json::json!(1));
        map.insert("bad\nforged=1\r\u{1b}[31m".to_owned(), serde_json::json!(1));
        map.insert("192.0.2.99".to_owned(), serde_json::json!(1));
        let bytes =
            serde_json::to_vec(&serde_json::Value::Object(map)).expect("test map serializes");
        let summary = json_key_summary(&bytes);
        assert_eq!(summary, "identification,mode+other:3");
        assert!(!summary.contains(SECRET), "summary leaked a key: {summary}");
        assert!(
            !summary.contains("forged"),
            "summary leaked a key: {summary}"
        );
        assert!(
            !summary.contains("192.0.2.99"),
            "summary leaked a key: {summary}"
        );
        assert!(
            !summary.contains('\n'),
            "summary leaked a control character"
        );
        assert!(
            !summary.contains('\r'),
            "summary leaked a control character"
        );
        assert!(
            !summary.contains('\u{1b}'),
            "summary leaked a control character"
        );
        assert!(!summary.contains("[31m"), "summary leaked a key: {summary}");
        assert_secret_free(&summary);
    }

    #[test]
    fn export_counts_only_safe_booleans() {
        let bytes = br#"{"system":{"hostname":" "},"wireless":{"interfaces":[
            {"apMode":true,"ptpMode":false,"enabled":true},
            {"apMode":false,"ptpMode":true,"enabled":false},
            {"apMode":false,"ptpMode":true}
        ]}}"#;
        // Missing `enabled` counts as enabled; the disabled PTP radio is excluded.
        assert_eq!(export_interface_counts(bytes), (2, 1, 1, true));
        assert_eq!(export_interface_counts(b"not json"), (0, 0, 0, true));
        assert_eq!(export_interface_counts(br"{}"), (0, 0, 0, true));
    }

    #[test]
    fn only_hostile_keys_return_other_count_only() {
        let bytes = br#"{"s3cr3t-value-must-not-leak":1,"192.0.2.99":2}"#;
        let summary = json_key_summary(bytes);
        assert_eq!(summary, "+other:2");
        assert!(!summary.contains(SECRET), "summary leaked a key: {summary}");
        assert!(
            !summary.contains("192.0.2.99"),
            "summary leaked a key: {summary}"
        );
    }

    #[test]
    fn allowed_keys_are_strictly_sorted_and_unique() {
        for pair in ALLOWED_KEYS.windows(2) {
            assert!(
                pair[0] < pair[1],
                "ALLOWED_KEYS is not strictly sorted: {:?} then {:?}",
                pair[0],
                pair[1]
            );
        }
        for key in ALLOWED_KEYS {
            assert!(
                ALLOWED_KEYS.binary_search(key).is_ok(),
                "ALLOWED_KEYS binary search missed {key}"
            );
        }
    }
}
