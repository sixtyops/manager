//! Prepare one full-document write over the pinned Tachyon session.

use reqwest::{Client, header::HeaderValue};
use serde_json::{Map, Value};

use crate::{
    queue::DispatchPermit,
    read_contract::{Credential, ReadError, Target},
};

use super::{network_error, read_body, read_session, tls};

/// JSON Pointer for the first Tachyon NTP server.
pub const NTP_SERVER: &str = "/services/ntp/servers/0";

pub(crate) struct PreparedNtp {
    session: Session,
    target_id: i64,
    pub(crate) before: Value,
    pub(crate) desired: Value,
}

pub(crate) enum WriteReply {
    Accepted,
    Refused,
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
    pub(crate) async fn validate(&self) -> Result<WriteReply, ReadError> {
        self.post("?dry_run=true").await
    }

    pub(crate) async fn send(self, permit: DispatchPermit) -> Result<WriteReply, ReadError> {
        if permit.target_id() != self.target_id {
            return Err(ReadError::IdentityMismatch);
        }
        self.post("").await
    }

    async fn post(&self, query: &str) -> Result<WriteReply, ReadError> {
        if self.before == self.desired {
            return Ok(WriteReply::Accepted);
        }
        let body = serde_json::to_vec(&self.desired).map_err(|_| ReadError::InvalidResponse)?;
        let response = self
            .session
            .client
            .post(format!("{}{query}", self.session.url))
            .header(reqwest::header::COOKIE, self.session.cookie.clone())
            .header(reqwest::header::CONTENT_TYPE, "application/json")
            .body(body)
            .send()
            .await
            .map_err(|err| network_error(&err, &self.session.verifier))?;
        let status = response.status();
        let body = read_body(response, &self.session.verifier).await?;
        if !status.is_success() {
            return Ok(WriteReply::Refused);
        }
        let value: Map<String, Value> =
            serde_json::from_slice(&body).map_err(|_| ReadError::InvalidResponse)?;
        if value.contains_key("error")
            || value.get("statusCode").and_then(Value::as_u64) == Some(401)
        {
            return Ok(WriteReply::Refused);
        }
        match value.get("success").and_then(Value::as_bool) {
            Some(true) => Ok(WriteReply::Accepted),
            Some(false) => Ok(WriteReply::Refused),
            None => Err(ReadError::InvalidResponse),
        }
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
