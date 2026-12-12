//! Prepare one full-document write over the pinned Tachyon session.

use reqwest::{Client, header::HeaderValue};
use serde_json::Value;

use crate::{
    queue::DispatchPermit,
    read_contract::{Credential, ReadError, Target},
};

use super::{read_session, reply, tls};

pub(crate) const fn ntp_evidence(_: &str, released: Option<&'static str>) -> Option<&'static str> {
    released
}

pub(crate) fn ntp_port_allowed(address: std::net::SocketAddr) -> bool {
    address.port() == 443
}

/// JSON Pointer for the first Tachyon NTP server.
pub const NTP_SERVER: &str = "/services/ntp/servers/0";
pub const SNMP_COMMUNITY: &str = "/services/snmp/v2/ro/community";

/// A prepared set of baseline changes. Missing fields remain untouched.
#[derive(Clone, Debug, Default, PartialEq)]
pub(crate) struct SafeFields {
    pub(crate) ntp: Option<String>,
    pub(crate) syslog: Option<String>,
    pub(crate) snmp_community: Option<String>,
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

pub(crate) async fn prepare_config(
    target_id: i64,
    target: &Target<'_>,
    credential: &Credential<'_>,
    firmware: &str,
    fields: &SafeFields,
) -> Result<PreparedNtp, ReadError> {
    let (session, before) = read_document(target, credential, firmware).await?;
    let desired = prepare_fields(&before, fields)?;
    if !preserves_unrelated(&before, &desired) {
        return Err(ReadError::InvalidResponse);
    }
    Ok(PreparedNtp {
        session,
        target_id,
        before,
        desired,
    })
}

pub(crate) async fn prepare_ntp(
    target_id: i64,
    target: &Target<'_>,
    credential: &Credential<'_>,
    firmware: &str,
    server: &str,
) -> Result<PreparedNtp, ReadError> {
    prepare_config(
        target_id,
        target,
        credential,
        firmware,
        &SafeFields {
            ntp: Some(server.into()),
            ..SafeFields::default()
        },
    )
    .await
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
        || !["TNA-301", "TNA-303X", "TNA-303L-65"]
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

/// Prepare baseline fields on a full Tachyon document without changing any
/// unrelated keys. The SNMP value must be a complete `services.snmp` object.
pub(crate) fn prepare_fields(before: &Value, fields: &SafeFields) -> Result<Value, ReadError> {
    if before.get("statusCode").is_some() || before.get("error").is_some() {
        return Err(ReadError::InvalidResponse);
    }
    let mut desired = before.clone();
    if let Some(value) = fields.ntp.as_ref() {
        let field = desired
            .pointer_mut(NTP_SERVER)
            .filter(|field| field.is_string())
            .ok_or(ReadError::InvalidResponse)?;
        *field = Value::String(value.clone());
    }
    if let Some(server) = fields.syslog.as_ref() {
        let services = desired
            .pointer_mut("/services")
            .and_then(Value::as_object_mut)
            .ok_or(ReadError::InvalidResponse)?;
        let remote = services
            .entry("remote_syslog")
            .or_insert_with(|| serde_json::json!({"port": 514, "proto": "udp", "mode": "remote"}));
        let remote = remote.as_object_mut().ok_or(ReadError::InvalidResponse)?;
        remote.entry("port").or_insert(Value::from(514));
        remote.entry("proto").or_insert(Value::String("udp".into()));
        remote
            .entry("mode")
            .or_insert(Value::String("remote".into()));
        if remote
            .get("server")
            .is_some_and(|target| !target.is_string())
            || server.is_empty()
        {
            return Err(ReadError::InvalidResponse);
        }
        remote.insert("server".into(), Value::String(server.clone()));
        remote.insert("enabled".into(), Value::Bool(true));
    }
    if let Some(community) = &fields.snmp_community {
        if community.is_empty() {
            return Err(ReadError::InvalidResponse);
        }
        for (path, value) in [
            ("/services/snmp/enabled", Value::Bool(true)),
            ("/services/snmp/v2/ro/enabled", Value::Bool(true)),
            (SNMP_COMMUNITY, Value::String(community.clone())),
        ] {
            let destination = desired
                .pointer_mut(path)
                .ok_or(ReadError::InvalidResponse)?;
            *destination = value;
        }
    }
    Ok(desired)
}

pub(crate) fn preserves_unrelated(before: &Value, desired: &Value) -> bool {
    let mut restored = desired.clone();
    for path in [
        NTP_SERVER,
        "/services/snmp/enabled",
        "/services/snmp/v2/ro/enabled",
        SNMP_COMMUNITY,
    ] {
        let (Some(old), Some(new)) = (before.pointer(path), restored.pointer_mut(path)) else {
            continue;
        };
        *new = old.clone();
    }
    let old_syslog = before.pointer("/services/remote_syslog");
    if let Some(services) = restored
        .pointer_mut("/services")
        .and_then(Value::as_object_mut)
    {
        match old_syslog {
            Some(old) => {
                services.insert("remote_syslog".into(), old.clone());
            }
            None => {
                services.remove("remote_syslog");
            }
        }
    }
    restored == *before
}

impl PreparedNtp {
    pub(crate) async fn validate(&self) -> Result<(), ReadError> {
        self.post("?dry_run=true").await
    }

    pub(crate) async fn send(self, permit: DispatchPermit) -> Result<(), ReadError> {
        if permit.target_id() != self.target_id {
            return Err(ReadError::IdentityMismatch);
        }
        self.post("").await
    }

    async fn post(&self, query: &str) -> Result<(), ReadError> {
        if self.before == self.desired {
            return Ok(());
        }
        let body = serde_json::to_vec(&self.desired).map_err(|_| ReadError::InvalidResponse)?;
        let request = self
            .session
            .client
            .post(format!("{}{query}", self.session.url))
            .header(reqwest::header::COOKIE, self.session.cookie.clone())
            .header(reqwest::header::CONTENT_TYPE, "application/json")
            .body(body);
        let (value, _) = reply(request, &self.session.verifier, true).await?;
        if value.get("success").and_then(Value::as_bool) == Some(true)
            && !value.contains_key("error")
        {
            Ok(())
        } else {
            Err(ReadError::InvalidResponse)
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
        let desired = prepare_fields(
            &before,
            &SafeFields {
                ntp: Some("new.example".into()),
                ..SafeFields::default()
            },
        );
        assert!(desired.is_ok());
        let desired = desired.unwrap_or_default();
        assert_eq!(desired.pointer(NTP_SERVER), Some(&json!("new.example")));
        assert!(
            prepare_fields(
                &json!({"services":{"ntp":{"servers":[]}}}),
                &SafeFields {
                    ntp: Some("new.example".into()),
                    ..SafeFields::default()
                }
            )
            .is_err()
        );
    }

    #[test]
    fn prepares_multiple_fields_and_preserves_unrelated_values() {
        let before = json!({"services": {
            "ntp": {"servers": ["old"]},
            "remote_syslog": {"server": "old-log", "port": 515, "proto": "tcp", "mode": "local", "enabled": false},
            "snmp": {"enabled": false, "v2": {"ro": {"enabled": false, "community": "private"}}}
        }, "network": {"zones": {"wan": {"vlan": 12}}}});
        let desired = prepare_fields(
            &before,
            &SafeFields {
                ntp: Some("time.example".into()),
                syslog: Some("log.example".into()),
                snmp_community: Some("public-secret".into()),
            },
        );
        assert!(desired.is_ok());
        let desired = desired.unwrap_or_default();
        assert_eq!(desired.pointer(NTP_SERVER), Some(&json!("time.example")));
        assert_eq!(
            desired.pointer("/services/remote_syslog/server"),
            Some(&json!("log.example"))
        );
        assert_eq!(
            desired.pointer("/services/remote_syslog/enabled"),
            Some(&json!(true))
        );
        assert_eq!(
            desired.pointer("/services/remote_syslog/port"),
            Some(&json!(515))
        );
        assert_eq!(
            desired.pointer(SNMP_COMMUNITY),
            Some(&json!("public-secret"))
        );
        assert_eq!(
            desired.pointer("/services/snmp/enabled"),
            Some(&json!(true))
        );
        assert!(preserves_unrelated(&before, &desired));
    }

    #[test]
    fn unchanged_fields_and_rejected_response_are_handled() {
        let before = json!({"services": {"ntp": {"servers": ["same"]}, "remote_syslog": {"server": "same"}, "snmp": {"enabled": false, "v2": {"ro": {"enabled": false, "community": "private"}}}}});
        let desired = prepare_fields(
            &before,
            &SafeFields {
                ntp: Some("same".into()),
                ..SafeFields::default()
            },
        );
        assert!(desired.is_ok());
        let desired = desired.unwrap_or_default();
        assert_eq!(desired, before);
        assert!(prepare_fields(&json!({"statusCode": 503}), &SafeFields::default()).is_err());
    }

    #[test]
    fn detects_collateral_document_changes() {
        let before = json!({"services": {"ntp": {"servers": ["old"]}, "remote_syslog": {"server": "old"}, "snmp": {"enabled": false, "v2": {"ro": {"enabled": false, "community": "private"}}}}, "keep": 1});
        let mut changed = before.clone();
        changed["keep"] = json!(2);
        assert!(!preserves_unrelated(&before, &changed));
    }

    #[test]
    fn syslog_defaults_are_added_without_replacing_existing_services() {
        let before = json!({
            "services": {"ntp": {"servers": ["time.example"]}, "snmp": {
                "enabled": false, "v2": {"ro": {"enabled": false, "community": "private"}}
            }},
            "system": {"hostname": "radio-1"}
        });
        let desired = prepare_fields(
            &before,
            &SafeFields {
                syslog: Some("log.example".into()),
                ..SafeFields::default()
            },
        );
        assert!(desired.is_ok());
        let desired = desired.unwrap_or_default();
        assert_eq!(
            desired.pointer("/services/remote_syslog/server"),
            Some(&json!("log.example"))
        );
        assert_eq!(
            desired.pointer("/services/remote_syslog/enabled"),
            Some(&json!(true))
        );
        assert_eq!(
            desired.pointer("/services/remote_syslog/port"),
            Some(&json!(514))
        );
        assert_eq!(
            desired.pointer("/services/remote_syslog/proto"),
            Some(&json!("udp"))
        );
        assert_eq!(
            desired.pointer("/services/remote_syslog/mode"),
            Some(&json!("remote"))
        );
        assert_eq!(desired.pointer("/system/hostname"), Some(&json!("radio-1")));
    }
}
