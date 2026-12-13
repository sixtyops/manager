use std::collections::BTreeSet;

use super::{Json, REQUIRED_EXPORT_SETTINGS, StatusCode, Value};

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
}
