//! Secret-free structural summaries for Wave read failures.
//!
//! Summaries contain only JSON object key names, array lengths, and
//! non-secret value type names. They never contain string values, numbers,
//! or any other payload data. Safe to emit on error paths only.

use serde_json::{Map, Value};

/// Summarize the root of a JSON payload without reading any values.
///
/// Objects return their sorted key names. Arrays return their length and a
/// summary of the first element. Other values return a type name. Input
/// that is not valid JSON returns `invalid_json`.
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
    let mut keys: Vec<&str> = map.keys().map(String::as_str).collect();
    keys.sort_unstable();
    if with_types {
        keys.iter()
            .map(|key| format!("{key}:{}", type_name(&map[*key])))
            .collect::<Vec<_>>()
            .join(",")
    } else {
        keys.join(",")
    }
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

fn describe_first(value: &Value, depth: usize) -> String {
    match value {
        Value::Object(map) => describe_object(map, true),
        other => describe(other, depth),
    }
}

#[cfg(test)]
mod tests {
    use super::{json_key_summary, nested_key_summary};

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
    fn root_object_returns_sorted_keys_only() {
        let bytes = format!(
            r#"{{"zebra":"{SECRET}","alpha":"admin","mid":42,"addr":"192.0.2.1","mac":"AA:BB:CC"}}"#
        );
        let summary = json_key_summary(bytes.as_bytes());
        assert_eq!(summary, "addr,alpha,mac,mid,zebra");
        assert_secret_free(&summary);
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
        assert_eq!(summary, "arr[len=2 first=a:str,b:num]");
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
        assert_eq!(json_key_summary(b"{}"), "");
        assert_eq!(json_key_summary(b"[]"), "arr[len=0 first=none]");
    }

    #[test]
    fn empty_path_summarizes_root() {
        let bytes = format!(r#"{{"token":"{SECRET}","statusCode":200}}"#);
        let summary = nested_key_summary(bytes.as_bytes(), &[]);
        assert_eq!(summary, "statusCode,token");
        assert_secret_free(&summary);
    }
}
