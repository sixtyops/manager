//! Bench-only projection of three settings. Never collect a full export.

use serde::Deserialize;
use serde_json::{Map, Value, json};
use tokio::time::timeout_at;
use zeroize::Zeroizing;

use super::{read::valid_id, rest, ssh_identity};
use crate::{
    read_contract::{Credential, Identity, ReadError, Role, Target},
    ssh,
    transport::Transport,
};

pub(crate) fn chr_location(raw: &str) -> Option<&str> {
    let site = raw.trim_matches(' ');
    if raw.len() > 120
        || !site.bytes().any(|b| b.is_ascii_alphanumeric())
        || !site
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b" _-.".contains(&b))
        || [
            "unassigned",
            "unknown",
            "unset",
            "none",
            "null",
            "undefined",
            "redacted",
            "nil",
        ]
        .iter()
        .any(|name| site.eq_ignore_ascii_case(name))
    {
        return None;
    }
    Some(site)
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Snmp {
    enabled: Zeroizing<String>,
    location: Zeroizing<String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Ip {
    #[serde(rename = "ip-forward")]
    forward: Zeroizing<String>,
}

fn object<T: serde::de::DeserializeOwned>(raw: &[u8]) -> Result<T, ReadError> {
    // Serde also accepts positional arrays for structs. Require the named properties.
    if raw.iter().find(|byte| !byte.is_ascii_whitespace()) != Some(&b'{') {
        return Err(ReadError::InvalidResponse);
    }
    serde_json::from_slice(raw).map_err(|_| ReadError::InvalidResponse)
}

fn flag(raw: &str) -> Result<bool, ReadError> {
    match raw {
        "true" | "yes" => Ok(true),
        "false" | "no" => Ok(false),
        _ => Err(ReadError::InvalidResponse),
    }
}

fn export(enabled: &str, location: &str, forward: &str) -> Result<Map<String, Value>, ReadError> {
    let site = chr_location(location).ok_or(ReadError::InvalidResponse)?;
    Ok(Map::from_iter([
        ("_manager_vendor".into(), Value::String("mikrotik".into())),
        (
            "native".into(),
            json!({
                "snmp":{"enabled":flag(enabled)?,"location":site},
                "ip":{"ip-forward":flag(forward)?}
            }),
        ),
    ]))
}

fn line(raw: &str) -> Result<&str, ReadError> {
    raw.strip_suffix("\r\n")
        .or_else(|| raw.strip_suffix('\n'))
        .filter(|value| !value.is_empty() && !value.chars().any(char::is_control))
        .ok_or(ReadError::InvalidResponse)
}

pub(crate) async fn snapshot(
    transport: Transport,
    target: Target<'_>,
    credential: &Credential<'_>,
    expected_firmware: &str,
) -> Result<(Identity, Map<String, Value>), ReadError> {
    let expected = target.expected;
    if !target.address.ip().is_loopback()
        || target.address.port() < 1024
        || (transport == Transport::Tls && !expected_firmware.starts_with("7."))
        || target.approved_pin.is_none()
        || expected.role != Role::Router
        || !expected.model.eq_ignore_ascii_case("CHR")
        || !expected
            .verified_serial
            .as_deref()
            .and_then(|id| id.strip_prefix("chr:"))
            .is_some_and(valid_id)
    {
        return Err(ReadError::IdentityMismatch);
    }
    timeout_at(target.deadline, async {
        match transport {
            Transport::Ssh => {
                let mut session = ssh::connect(&target, credential).await?;
                let identity = ssh_identity(&mut session, &target).await?;
                if identity.firmware != expected_firmware {
                    return Err(ReadError::IdentityMismatch);
                }
                let [enabled, location, forward] = ssh::CHR_SETTINGS;
                let enabled = Zeroizing::new(session.read(enabled).await?);
                let location = Zeroizing::new(session.read(location).await?);
                let forward = Zeroizing::new(session.read(forward).await?);
                Ok((
                    identity,
                    export(line(&enabled)?, line(&location)?, line(&forward)?)?,
                ))
            }
            Transport::Tls => {
                let client = rest::open(&target, credential).await?;
                let identity = client.identity(&target).await?;
                if identity.firmware != expected_firmware {
                    return Err(ReadError::IdentityMismatch);
                }
                let snmp: Snmp = object(&client.body("snmp?.proplist=enabled,location").await?)?;
                let ip: Ip = object(&client.body("ip/settings?.proplist=ip-forward").await?)?;
                Ok((
                    identity,
                    export(&snmp.enabled, &snmp.location, &ip.forward)?,
                ))
            }
        }
    })
    .await
    .map_err(|_| ReadError::Deadline)?
}

#[cfg(test)]
mod tests;
