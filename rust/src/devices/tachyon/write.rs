//! Prepare one full-document write over the pinned Tachyon session.

use reqwest::{Client, header::HeaderValue};
use serde_json::Value;

use crate::{
    queue::DispatchPermit,
    read_contract::{Credential, ReadError, Target},
};

use super::{read_session, reply, tls};

/// JSON Pointer for the first Tachyon NTP server.
pub const NTP_SERVER: &str = "/services/ntp/servers/0";

/// The old and new values of the only field the adapter changes.
pub struct NtpChange {
    pub before: String,
    pub after: String,
}

/// Ask the pinned AP to validate the first-server change.
/// Return `None` if the server already matches. This call leaves the config intact.
///
/// # Errors
///
/// Returns a safe read error for a failed identity check, export, dry run, or deadline.
pub async fn dry_run_ntp(
    target: &Target<'_>,
    credential: &Credential<'_>,
    firmware: &str,
    server: &str,
) -> Result<Option<NtpChange>, ReadError> {
    tokio::time::timeout_at(target.deadline, async {
        let prepared = prepare_ntp(0, target, credential, firmware, server).await?;
        if !prepared.validate().await {
            return Err(ReadError::InvalidResponse);
        }
        let before = prepared
            .before
            .pointer(NTP_SERVER)
            .and_then(Value::as_str)
            .ok_or(ReadError::InvalidResponse)?;
        Ok((prepared.before != prepared.desired).then(|| NtpChange {
            before: before.into(),
            after: server.into(),
        }))
    })
    .await
    .map_err(|_| ReadError::Deadline)?
}

pub(crate) struct PreparedNtp {
    session: Session,
    target_id: i64,
    pub(crate) before: Value,
    pub(crate) desired: Value,
}

struct Session {
    client: Client,
    verifier: std::sync::Arc<tls::PinVerifier>,
    cookie: HeaderValue,
    url: String,
}

pub(crate) async fn prepare_ntp(
    target_id: i64,
    target: &Target<'_>,
    credential: &Credential<'_>,
    firmware: &str,
    server: &str,
) -> Result<PreparedNtp, ReadError> {
    let (session, before) = read_document(target, credential, firmware).await?;
    let desired = replace_server(&before, server)?;
    Ok(PreparedNtp {
        session,
        target_id,
        before,
        desired,
    })
}

pub(crate) async fn read_ntp_document(
    target: &Target<'_>,
    credential: &Credential<'_>,
    firmware: &str,
) -> Result<Value, ReadError> {
    Ok(read_document(target, credential, firmware).await?.1)
}

async fn read_document(
    target: &Target<'_>,
    credential: &Credential<'_>,
    firmware: &str,
) -> Result<(Session, Value), ReadError> {
    if target.approved_pin.is_none() || target.expected.verified_serial.is_none() {
        return Err(ReadError::IdentityMismatch);
    }
    let (client, verifier) = tls::client(target.approved_pin)?;
    let base = format!("https://{}", target.address);
    let (identity, config, cookie) =
        read_session(&client, &base, credential, &verifier, target, true).await?;
    if identity.firmware != firmware
        || !["TNA-301", "TNA-303X"]
            .iter()
            .any(|model| identity.model.eq_ignore_ascii_case(model))
    {
        return Err(ReadError::IdentityMismatch);
    }
    let session = Session {
        client,
        verifier,
        cookie,
        url: format!("{base}/cgi.lua/config"),
    };
    Ok((
        session,
        Value::Object(config.ok_or(ReadError::InvalidResponse)?),
    ))
}

fn replace_server(before: &Value, server: &str) -> Result<Value, ReadError> {
    if before.get("statusCode").is_some() || before.get("error").is_some() {
        return Err(ReadError::InvalidResponse);
    }
    let mut desired = before.clone();
    let field = desired
        .pointer_mut(NTP_SERVER)
        .filter(|value| value.is_string())
        .ok_or(ReadError::InvalidResponse)?;
    *field = Value::String(server.into());
    Ok(desired)
}

impl PreparedNtp {
    pub(crate) async fn validate(&self) -> bool {
        self.before == self.desired || self.post("?dry_run=true").await
    }

    pub(crate) async fn send(self, permit: DispatchPermit) -> bool {
        permit.target_id() == self.target_id && (self.before == self.desired || self.post("").await)
    }

    async fn post(&self, query: &str) -> bool {
        let Ok(body) = serde_json::to_vec(&self.desired) else {
            return false;
        };
        let request = self
            .session
            .client
            .post(format!("{}{query}", self.session.url))
            .header(reqwest::header::COOKIE, self.session.cookie.clone())
            .header(reqwest::header::CONTENT_TYPE, "application/json")
            .body(body);
        reply(request, &self.session.verifier, true)
            .await
            .is_ok_and(|(value, _)| {
                value.get("success").and_then(Value::as_bool) == Some(true)
                    && !value.contains_key("error")
            })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn changes_only_the_first_existing_server() {
        let before = json!({
            "services": {"ntp": {"enabled": false, "servers": ["old.example", "backup.example"]}},
            "other": {"unknown": [1, 2]}
        });
        let mut desired = replace_server(&before, "new.example").unwrap();
        assert_eq!(desired.pointer(NTP_SERVER), Some(&json!("new.example")));
        *desired.pointer_mut(NTP_SERVER).unwrap() = json!("old.example");
        assert_eq!(desired, before);
        assert!(
            replace_server(&json!({"services":{"ntp":{"servers":[]}}}), "new.example").is_err()
        );
    }
}
