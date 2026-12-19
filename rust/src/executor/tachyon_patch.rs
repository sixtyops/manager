//! Allowlisted Tachyon baseline patch for the fenced config executor.
//!
//! Every pointer comes from `tests/fixtures/tachyon/switch_config.json`, the
//! only full Tachyon config export in the repository. AP and CPE exports use
//! the same `services`, `system` and `network` trees. Fields without a
//! fixture-proven key fail closed.

use std::net::IpAddr;

use serde_json::{Map, Value};

use crate::read_contract::Role;

/// First NTP server. The bench proves this key on AP firmware.
pub(crate) const NTP_SERVER: &str = "/services/ntp/servers/0";
pub(crate) const SYSLOG_SERVER: &str = "/services/remote_syslog/server";
pub(crate) const SYSLOG_ENABLED: &str = "/services/remote_syslog/enabled";
pub(crate) const TIMEZONE_NAME: &str = "/system/time/timezonename";
const TIMEZONE_ADVANCED: &str = "/system/time/use_adv_tz";
pub(crate) const WAN_DNS: &str = "/network/zones/wan/dns";
const WAN_MODE: &str = "/network/zones/wan/mode";

/// The patch writes only these pointers.
const WRITTEN: [&str; 5] = [
    NTP_SERVER,
    SYSLOG_SERVER,
    SYSLOG_ENABLED,
    TIMEZONE_NAME,
    WAN_DNS,
];

#[derive(Debug, PartialEq, Eq, thiserror::Error)]
pub(crate) enum PatchError {
    #[error("The field {0} is not a Tachyon baseline field")]
    UnknownField(String),
    #[error("Tachyon {0} has no proven config key")]
    Unsupported(&'static str),
    #[error("The {0} value is malformed")]
    Malformed(&'static str),
    #[error("The device config has no usable {0} key")]
    MissingKey(&'static str),
    #[error("The patch has no fields")]
    Empty,
    #[error("Tachyon config writes support only AP and CPE roles")]
    Role,
}

/// A typed set of approved Tachyon baseline values. Absent fields stay
/// untouched. The patch never writes credentials, SNMP, addresses or routes.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct TachyonConfigPatch {
    ntp: Option<String>,
    syslog: Option<String>,
    timezone: Option<String>,
    dns: Option<Vec<IpAddr>>,
}

impl TachyonConfigPatch {
    /// Replace the first existing NTP server.
    pub(crate) fn ntp(server: &str) -> Result<Self, PatchError> {
        Ok(Self {
            ntp: Some(host("ntp", server)?),
            ..Self::default()
        })
    }

    /// Parse an approved change map. Reject unknown, unsupported and
    /// malformed fields before any device read.
    pub(crate) fn from_changes(changes: &Map<String, Value>) -> Result<Self, PatchError> {
        let mut patch = Self::default();
        for (field, value) in changes {
            match field.as_str() {
                "ntp" => patch.ntp = Some(host("ntp", string("ntp", value)?)?),
                "syslog" => patch.syslog = Some(host("syslog", string("syslog", value)?)?),
                "timezone" => patch.timezone = Some(timezone(value)?),
                "dns" => patch.dns = Some(dns(value)?),
                // No Tachyon fixture has a wireless config tree, so the
                // client isolation key is unknown on AP and CPE.
                "client_isolation" => return Err(PatchError::Unsupported("client_isolation")),
                // `services.http` holds only `enabled`, `port` and `port_tls`.
                // No key forces HTTPS, and `enabled: false` can stop the
                // management API that Manager reads.
                "https_only" => return Err(PatchError::Unsupported("https_only")),
                _ => return Err(PatchError::UnknownField(field.clone())),
            }
        }
        if patch == Self::default() {
            return Err(PatchError::Empty);
        }
        Ok(patch)
    }

    /// The approved NTP server that the permit binds to the plan.
    pub(crate) fn ntp_server(&self) -> Option<&str> {
        self.ntp.as_deref()
    }

    /// Apply the patch to a full config export. The result differs from
    /// `before` only at allowlisted pointers.
    pub(crate) fn apply(&self, before: &Value, role: Role) -> Result<Value, PatchError> {
        if !matches!(role, Role::Ap | Role::Cpe) {
            return Err(PatchError::Role);
        }
        if before.get("statusCode").is_some() || before.get("error").is_some() {
            return Err(PatchError::MissingKey("config"));
        }
        let mut desired = before.clone();
        if let Some(server) = &self.ntp {
            set_string(&mut desired, NTP_SERVER, "ntp", server)?;
        }
        if let Some(server) = &self.syslog {
            set_string(&mut desired, SYSLOG_SERVER, "syslog", server)?;
            let enabled = desired
                .pointer_mut(SYSLOG_ENABLED)
                .filter(|value| value.is_boolean())
                .ok_or(PatchError::MissingKey("syslog"))?;
            *enabled = Value::Bool(true);
        }
        if let Some(name) = &self.timezone {
            // With the advanced POSIX rule on, firmware ignores the zone name.
            if before.pointer(TIMEZONE_ADVANCED) != Some(&Value::Bool(false)) {
                return Err(PatchError::MissingKey("timezone"));
            }
            set_string(&mut desired, TIMEZONE_NAME, "timezone", name)?;
        }
        if let Some(servers) = &self.dns {
            // A DHCP WAN zone takes DNS from the lease.
            if before.pointer(WAN_MODE).and_then(Value::as_str) != Some("static") {
                return Err(PatchError::MissingKey("dns"));
            }
            let field = desired
                .pointer_mut(WAN_DNS)
                .filter(|value| {
                    value
                        .as_array()
                        .is_some_and(|list| list.iter().all(Value::is_string))
                })
                .ok_or(PatchError::MissingKey("dns"))?;
            *field = Value::Array(
                servers
                    .iter()
                    .map(|server| Value::String(server.to_string()))
                    .collect(),
            );
        }
        if !preserves_unrelated(before, &desired) {
            return Err(PatchError::MissingKey("config"));
        }
        Ok(desired)
    }
}

/// True if `desired` matches `before` after the allowlisted pointers are
/// restored.
pub(crate) fn preserves_unrelated(before: &Value, desired: &Value) -> bool {
    let mut restored = desired.clone();
    for path in WRITTEN {
        match (before.pointer(path), restored.pointer_mut(path)) {
            (Some(old), Some(new)) => *new = old.clone(),
            (None, None) => {}
            _ => return false,
        }
    }
    restored == *before
}

fn set_string(
    document: &mut Value,
    path: &str,
    field: &'static str,
    value: &str,
) -> Result<(), PatchError> {
    let slot = document
        .pointer_mut(path)
        .filter(|slot| slot.is_string())
        .ok_or(PatchError::MissingKey(field))?;
    *slot = Value::String(value.to_owned());
    Ok(())
}

fn string<'a>(field: &'static str, value: &'a Value) -> Result<&'a str, PatchError> {
    value.as_str().ok_or(PatchError::Malformed(field))
}

/// Accept one IP address or DNS host name.
fn host(field: &'static str, value: &str) -> Result<String, PatchError> {
    let valid = value.parse::<IpAddr>().is_ok()
        || (!value.is_empty()
            && value.len() <= 253
            && value.split('.').all(|label| {
                !label.is_empty()
                    && label.len() <= 63
                    && !label.starts_with('-')
                    && !label.ends_with('-')
                    && label
                        .bytes()
                        .all(|b| b.is_ascii_alphanumeric() || b == b'-')
            }));
    if valid {
        Ok(value.to_owned())
    } else {
        Err(PatchError::Malformed(field))
    }
}

fn timezone(value: &Value) -> Result<String, PatchError> {
    let name = string("timezone", value)?;
    if name.contains('/') && jiff::tz::TimeZone::get(name).is_ok() {
        Ok(name.to_owned())
    } else {
        Err(PatchError::Malformed("timezone"))
    }
}

/// One or two IPv4 resolvers. IPv6 resolvers use the separate `dns6` key.
fn dns(value: &Value) -> Result<Vec<IpAddr>, PatchError> {
    let items = match value {
        Value::String(_) => std::slice::from_ref(value),
        Value::Array(items) => items.as_slice(),
        _ => return Err(PatchError::Malformed("dns")),
    };
    if !(1..=2).contains(&items.len()) {
        return Err(PatchError::Malformed("dns"));
    }
    items
        .iter()
        .map(|item| {
            item.as_str()
                .and_then(|text| text.parse::<IpAddr>().ok())
                .filter(IpAddr::is_ipv4)
                .ok_or(PatchError::Malformed("dns"))
        })
        .collect()
}

#[cfg(test)]
#[path = "tachyon_patch_tests.rs"]
mod tests;
