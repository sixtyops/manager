use std::collections::BTreeSet;

use super::{AX_EXPORT_SETTINGS, Json, REQUIRED_EXPORT_SETTINGS, StatusCode, Value};

// A device can use a MAC, serial or session token as an object key.
fn schema(json: &Json) -> BTreeSet<String> {
    let mut keys = BTreeSet::new();
    for (prefix, fields) in [
        ("", Some(json)),
        (
            "device_props.",
            json.get("device_props").and_then(Value::as_object),
        ),
    ] {
        for (key, value) in fields.into_iter().flatten() {
            if !matches!(
                key.as_str(),
                "success"
                    | "statusCode"
                    | "msg"
                    | "device_props"
                    | "template_props"
                    | "cambiumDeviceSerialNumber"
                    | "systemConfigSerialNumber"
                    | "cambiumEPMPMSN"
                    | "cambiumHWModel"
                    | "cambiumCurrentuImageVersion"
                    | "systemConfigDeviceName"
                    | "wirelessInterfaceProtocolMode"
                    | "wirelessInterfaceMode"
                    | "wirelessInterfacePTPMode"
                    | "snmpSystemLocation"
                    | "sysLocation"
                    | "snmpLocation"
                    | "cambiumAPConnectedSTATable"
                    | "cambiumAPConnectedSTAListTable"
                    | "connectedSTAList"
                    | "connectedStations"
                    | "staList"
                    | "stations"
            ) && !REQUIRED_EXPORT_SETTINGS.contains(&key.as_str())
                && !AX_EXPORT_SETTINGS.contains(&key.as_str())
            {
                continue;
            }
            if let Some(rows) = value.as_array() {
                for row in rows.iter().filter_map(Value::as_object) {
                    for column in [
                        "connectedSTAMAC",
                        "connectedSTAIP",
                        "connectedSTAModelName",
                        "connectedSTAListMAC",
                        "connectedSTAListIP",
                        "model",
                        "mac",
                        "ipv4",
                    ] {
                        if let Some(cell) = row.get(column) {
                            keys.insert(format!("{prefix}{key}[].{column}:{}", kind(cell)));
                        }
                    }
                }
            }
            let kind = kind(value);
            keys.insert(format!("{prefix}{key}:{kind}"));
        }
    }
    keys
}

fn kind(value: &Value) -> &'static str {
    match value {
        Value::Null => "null",
        Value::Bool(_) => "boolean",
        Value::Number(_) => "number",
        Value::String(_) => "string",
        Value::Array(_) => "array",
        Value::Object(_) => "object",
    }
}

pub(super) fn rejected(step: &'static str, status: Option<StatusCode>, json: Option<&Json>) {
    let keys = json.map_or_default(schema);
    tracing::warn!(
        step,
        status = status.map(|s| s.as_u16()),
        ?keys,
        "cambium.read_rejected"
    );
}

// Calibrate generation markers without logging values. Device keys can hold a
// MAC or serial, so keep only camelCase names with a static hardware hint.
fn hardware_keys(props: &Json) -> BTreeSet<String> {
    const HINTS: [&str; 10] = [
        "Model", "Product", "Sku", "SKU", "HW", "SW", "Hardware", "Platform", "Board", "Type",
    ];
    props
        .iter()
        .filter(|(key, _)| {
            key.len() <= 64
                && key.starts_with(|c: char| c.is_ascii_lowercase())
                && key.bytes().all(|byte| byte.is_ascii_alphanumeric())
                && HINTS.iter().any(|hint| key.contains(hint))
        })
        .map(|(key, value)| format!("{key}:{}", kind(value)))
        .collect()
}

/// Log the public SKU, generation and firmware of a newly discovered radio,
/// with hardware hint names from the config and runtime status replies.
pub(super) fn discovered(
    sku: u32,
    model: &str,
    firmware: &str,
    config: &Json,
    runtime: Option<&Json>,
) {
    let config = config
        .get("device_props")
        .and_then(Value::as_object)
        .map_or_default(hardware_keys);
    let runtime = runtime.map_or_default(hardware_keys);
    tracing::info!(
        sku,
        model,
        firmware,
        ?config,
        ?runtime,
        "cambium.discovered"
    );
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_static_schema_names_and_types_survive() {
        let input = serde_json::json!({
            "success": 0, "msg": "sensitive", "stok": "private",
            "device_props": {"192.0.2.1": {}, "aa:bb:cc:dd:ee:ff": 1,
                "opaqueIdentifier": true, "cambiumDeviceSerialNumber": "private",
                "staList": [{"secret": "private", "mac": "private", "connectedSTAModelName": "private"}]}
        });
        let keys = schema(input.as_object().expect("fixture"));
        assert_eq!(
            keys.into_iter().collect::<Vec<_>>(),
            [
                "device_props.cambiumDeviceSerialNumber:string",
                "device_props.staList:array",
                "device_props.staList[].connectedSTAModelName:string",
                "device_props.staList[].mac:string",
                "device_props:object",
                "msg:string",
                "success:number"
            ]
        );
    }

    #[test]
    fn hardware_keys_drop_values_and_device_identifiers() {
        let props = serde_json::json!({
            "cambiumHWInfo": 3, "systemProductModel": "private",
            "aa:bb:cc:dd:ee:ff": "Model", "E6XX123Model": 1, "networkMode": "1",
            "cambiumDeviceSerialNumber": "private"
        });
        let keys = hardware_keys(props.as_object().expect("fixture"));
        assert_eq!(
            keys.into_iter().collect::<Vec<_>>(),
            ["cambiumHWInfo:number", "systemProductModel:string"]
        );
    }
}
