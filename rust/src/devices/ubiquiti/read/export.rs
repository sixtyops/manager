use reqwest::header::HeaderValue;
use serde_json::{Map, Value};

use crate::read_contract::{ReadError, Role};

use super::{Export, ProtocolStatus, Reader, Result, TOKEN, check_status, parse_json_object};

pub(crate) fn system_cfg(
    bytes: &[u8],
) -> std::result::Result<(Map<String, Value>, Role), ReadError> {
    let text = std::str::from_utf8(bytes).map_err(|_| ReadError::InvalidResponse)?;
    let mut entries = Map::new();
    for line in text.lines().map(str::trim) {
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let (key, value) = line.split_once('=').ok_or(ReadError::InvalidResponse)?;
        if key.is_empty()
            || !key
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || b"._-".contains(&byte))
            || value.chars().any(char::is_control)
            || entries
                .insert(key.into(), Value::String(value.into()))
                .is_some()
        {
            return Err(ReadError::InvalidResponse);
        }
    }
    let role = cfg_role(&entries)?;
    Ok((entries, role))
}

fn cfg_role(entries: &Map<String, Value>) -> std::result::Result<Role, ReadError> {
    if entries
        .get("system.hostname")
        .and_then(Value::as_str)
        .is_none_or(|name| name.trim().is_empty())
    {
        return Err(ReadError::InvalidResponse);
    }
    let mut role = None;
    for (key, value) in entries {
        let Some(index) = key
            .strip_prefix("wireless.")
            .and_then(|field| field.strip_suffix(".mode"))
            .filter(|index| !index.is_empty() && index.bytes().all(|byte| byte.is_ascii_digit()))
        else {
            continue;
        };
        if entries
            .get(&format!("wireless.{index}.status"))
            .and_then(Value::as_str)
            == Some("disabled")
        {
            continue;
        }
        let current = match value.as_str() {
            Some("master" | "ap") => Role::Ap,
            Some("managed" | "sta" | "station") => Role::Cpe,
            _ => return Err(ReadError::InvalidResponse),
        };
        if role.is_some_and(|role| role != current) {
            return Err(ReadError::InvalidResponse);
        }
        role = Some(current);
    }
    role.ok_or(ReadError::InvalidResponse)
}

fn role(bytes: &[u8]) -> Result<Role> {
    if bytes.iter().find(|byte| !byte.is_ascii_whitespace()) != Some(&b'{') {
        return Ok(system_cfg(bytes)?.1);
    }
    let status: ProtocolStatus = parse_json_object(bytes).ok_or(ReadError::InvalidResponse)?;
    check_status(status.status_code.unwrap_or(200), true)?;
    if status.error != 0 {
        return Err(ReadError::Authentication.into());
    }
    let config: Export = serde_json::from_slice(bytes).map_err(|_| ReadError::InvalidResponse)?;
    let mut enabled = config
        .wireless
        .interfaces
        .iter()
        .filter(|interface| interface.enabled);
    let first = enabled.next().ok_or(ReadError::InvalidResponse)?;
    if config.system.hostname.trim().is_empty()
        || first.ptp_mode
        || enabled.any(|interface| interface.ptp_mode || interface.ap_mode != first.ap_mode)
    {
        return Err(ReadError::InvalidResponse.into());
    }
    Ok(if first.ap_mode { Role::Ap } else { Role::Cpe })
}

impl Reader<'_> {
    pub(super) async fn export(&self, token: &HeaderValue) -> Result<(Role, Vec<u8>)> {
        let response = self
            .send(
                self.client
                    .get(self.url("/system/airos/configuration"))
                    .header(TOKEN, token.clone()),
            )
            .await?;
        let status = response.status();
        if status.is_redirection() {
            return Err(ReadError::Redirect.into());
        }
        check_status(status.as_u16(), true)?;
        let bytes = Self::body(response, self.work_deadline).await?;
        let role = role(&bytes).inspect_err(|_| {
            super::warn_export_rejected(&bytes, "invalid_response", status.as_u16());
        })?;
        Ok((role, bytes))
    }
}
