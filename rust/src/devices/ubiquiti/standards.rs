use serde_json::Value;

use super::{ip_list, nonempty};

pub(super) fn extract(field: &str, root: &Value) -> Option<Value> {
    let path = match field {
        "ntp" if root.pointer("/services/ntpClient/enabled") != Some(&Value::Bool(false)) => {
            "/services/ntpClient/server"
        }
        "syslog" if root.pointer("/services/systemLog/enabled") != Some(&Value::Bool(false)) => {
            "/services/systemLog/remoteIp"
        }
        "snmp" if root.pointer("/services/snmpAgent/enabled") != Some(&Value::Bool(false)) => {
            "/services/snmpAgent/community"
        }
        "dns" => return ip_list(root.pointer("/network/dnsServers")?.as_array()?.iter()),
        "client_isolation" => {
            // Wave stores isolation per AP-mode interface; a mixed device never matches.
            let flags = root
                .pointer("/wireless/interfaces")?
                .as_array()?
                .iter()
                .filter(|interface| interface.get("apMode") == Some(&Value::Bool(true)))
                .map(|interface| {
                    interface
                        .get("clientIsolation")
                        .filter(|flag| flag.is_boolean())
                })
                .collect::<Option<Vec<_>>>()?;
            let first = flags.first()?;
            return Some(if flags.iter().all(|flag| flag == first) {
                (*first).clone()
            } else {
                Value::Array(flags.into_iter().cloned().collect())
            });
        }
        _ => return None,
    };
    nonempty(root.pointer(path))
}
