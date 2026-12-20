use serde_json::Value;

use super::{ip_list, nonempty};

pub(super) fn extract(field: &str, root: &Value) -> Option<Value> {
    let path = match field {
        "ntp" => "/services/ntp/servers/0",
        "syslog"
            if root.pointer("/services/remote_syslog/enabled") != Some(&Value::Bool(false)) =>
        {
            "/services/remote_syslog/server"
        }
        "snmp"
            if root.pointer("/services/snmp/enabled") != Some(&Value::Bool(false))
                && root.pointer("/services/snmp/v2/ro/enabled") != Some(&Value::Bool(false)) =>
        {
            "/services/snmp/v2/ro/community"
        }
        "timezone" => {
            let time = root.pointer("/system/time")?;
            let path = if time.get("use_adv_tz")?.as_bool()? {
                "/adv_tz"
            } else {
                "/timezonename"
            };
            return nonempty(time.pointer(path));
        }
        "dns" => {
            let wan = root.pointer("/network/zones/wan")?;
            match wan.get("mode")?.as_str()? {
                "static" => {}
                "dhcp" if wan.pointer("/dhcp/custom_dns") == Some(&Value::Bool(true)) => {}
                _ => return None,
            }
            return ip_list(wan.get("dns")?.as_array()?.iter());
        }
        _ => return None,
    };
    nonempty(root.pointer(path))
}
