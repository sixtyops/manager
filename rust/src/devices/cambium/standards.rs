use serde_json::Value;

use super::{ip_list, nonempty};

pub(super) fn extract(field: &str, root: &Value) -> Option<Value> {
    let property = |key: &str| {
        root.get(key)
            .or_else(|| root.pointer(&format!("/device_props/{key}")))
    };
    match field {
        "ntp" => nonempty(property("systemNtpServerPrimaryIP")),
        "syslog" if property("syslogServerTypeFirst").and_then(Value::as_str) != Some("0") => {
            nonempty(property("syslogServerIPFirst"))
        }
        "snmp" => nonempty(property("snmpReadOnlyCommunity")),
        "dns" => {
            // Firmware 5.10.3+ exports bridge-mode DNS.
            ip_list(
                [
                    "networkBridgeDNSIPAddrPrimary",
                    "networkBridgeDNSIPAddrSecondary",
                ]
                .into_iter()
                .filter_map(property)
                .filter(|server| server.as_str() != Some("")),
            )
        }
        _ => None,
    }
}
