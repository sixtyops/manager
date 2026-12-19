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

const SYSLOG: &str = "/services/remote_syslog/server";
const REMOTE_SYSLOG: &str = "/services/remote_syslog";
const TIMEZONE: &str = "/system/time/timezonename";
const DNS: &str = "/network/zones/wan/dns";

#[derive(Default)]
pub(crate) struct SafeFields {
    /// Keep the approved secret reference in the patch. Resolve its value separately.
    pub(crate) changes: Value,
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
    let (identity, config, cookie, _) =
        read_session(&client, &base, credential, &verifier, target, true).await?;
    if identity.firmware != firmware
        || !crate::devices::registry::is_supported_tachyon_write_model(&identity.model)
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

fn valid_dns(value: &Value) -> bool {
    value.as_array().is_some_and(|servers| {
        (1..=2).contains(&servers.len())
            && servers.iter().all(|ip| {
                ip.as_str()
                    .is_some_and(|s| s.parse::<std::net::Ipv4Addr>().is_ok())
            })
    })
}

fn replace(document: &mut Value, path: &str, value: &Value) -> Result<(), ReadError> {
    let current = document
        .pointer_mut(path)
        .ok_or(ReadError::InvalidResponse)?;
    if std::mem::discriminant(current) != std::mem::discriminant(value) {
        return Err(ReadError::InvalidResponse);
    }
    current.clone_from(value);
    Ok(())
}

fn set_syslog(document: &mut Value, server: &str) -> Result<(), ReadError> {
    let remote = document
        .get_mut("services")
        .and_then(Value::as_object_mut)
        .ok_or(ReadError::InvalidResponse)?
        .entry("remote_syslog")
        .or_insert_with(|| Value::Object(serde_json::Map::new()))
        .as_object_mut()
        .ok_or(ReadError::InvalidResponse)?;
    if server.trim().is_empty() || remote.get("server").is_some_and(|old| !old.is_string()) {
        return Err(ReadError::InvalidResponse);
    }
    remote.entry("port").or_insert(Value::from(514));
    remote.entry("proto").or_insert_with(|| Value::from("udp"));
    remote
        .entry("mode")
        .or_insert_with(|| Value::from("remote"));
    remote.insert("server".into(), Value::from(server));
    remote.insert("enabled".into(), Value::Bool(true));
    Ok(())
}

pub(crate) fn prepare_fields(before: &Value, fields: &SafeFields) -> Result<Value, ReadError> {
    let changes = fields
        .changes
        .as_object()
        .ok_or(ReadError::InvalidResponse)?;
    if changes.is_empty()
        || before.get("statusCode").is_some()
        || before.get("error").is_some()
        || changes.contains_key("snmp") != fields.snmp_community.is_some()
    {
        return Err(ReadError::InvalidResponse);
    }
    let mut desired = before.clone();
    for (field, value) in changes {
        let text = value.as_str().filter(|s| !s.trim().is_empty());
        match field.as_str() {
            "ntp"
                if text.is_some()
                    && before
                        .pointer("/services/ntp/servers")
                        .is_some_and(Value::is_array) =>
            {
                replace(&mut desired, NTP_SERVER, value)?;
            }
            "syslog" => set_syslog(&mut desired, text.ok_or(ReadError::InvalidResponse)?)?,
            "timezone"
                if before.pointer("/system/time/use_adv_tz") == Some(&Value::Bool(false))
                    && text.is_some_and(|name| {
                        name.contains('/') && jiff::tz::TimeZone::get(name).is_ok()
                    }) =>
            {
                replace(&mut desired, TIMEZONE, value)?;
            }
            "dns"
                if before
                    .pointer("/network/zones/wan/mode")
                    .and_then(Value::as_str)
                    == Some("static")
                    && valid_dns(value) =>
            {
                replace(&mut desired, DNS, value)?;
            }
            // Keep the legacy compliance bundle within its existing scope.
            "snmp"
                if changes.contains_key("ntp")
                    && !changes.contains_key("dns")
                    && !changes.contains_key("timezone") =>
            {
                let community = fields
                    .snmp_community
                    .as_ref()
                    .filter(|s| !s.is_empty())
                    .ok_or(ReadError::InvalidResponse)?;
                replace(&mut desired, "/services/snmp/enabled", &Value::Bool(true))?;
                replace(
                    &mut desired,
                    "/services/snmp/v2/ro/enabled",
                    &Value::Bool(true),
                )?;
                replace(
                    &mut desired,
                    SNMP_COMMUNITY,
                    &Value::String(community.clone()),
                )?;
            }
            _ => return Err(ReadError::InvalidResponse),
        }
    }
    Ok(desired)
}

pub(crate) fn preserves_unrelated(before: &Value, desired: &Value) -> bool {
    let mut expected = before.clone();
    if before.pointer(REMOTE_SYSLOG) != desired.pointer(REMOTE_SYSLOG) {
        let Some(server) = desired.pointer(SYSLOG).and_then(Value::as_str) else {
            return false;
        };
        if set_syslog(&mut expected, server).is_err() {
            return false;
        }
    }
    for path in [
        NTP_SERVER,
        TIMEZONE,
        DNS,
        "/services/snmp/enabled",
        "/services/snmp/v2/ro/enabled",
        SNMP_COMMUNITY,
    ] {
        let (Some(old), Some(new)) = (expected.pointer_mut(path), desired.pointer(path)) else {
            continue;
        };
        old.clone_from(new);
    }
    expected == *desired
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
                changes: json!({"ntp":"new.example"}),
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
                    changes: json!({"ntp":"new.example"}),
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
                changes: json!({"ntp":"time.example", "syslog":"log.example", "snmp":{"secret":{"id":"fixture","version":1}}}),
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
                changes: json!({"ntp":"same"}),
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

    fn syslog_fields() -> SafeFields {
        SafeFields {
            changes: json!({"syslog":"log.example"}),
            ..SafeFields::default()
        }
    }

    #[test]
    fn syslog_creates_remote_syslog_when_absent() -> Result<(), ReadError> {
        let before = json!({"services":{"other":1}});
        let mut desired = prepare_fields(&before, &syslog_fields())?;
        assert_eq!(
            desired,
            json!({"services":{"other":1,"remote_syslog":{
                "server":"log.example","enabled":true,"port":514,"proto":"udp","mode":"remote"
            }}})
        );
        assert!(preserves_unrelated(&before, &desired));
        desired["services"]["remote_syslog"]["port"] = json!(515);
        assert!(!preserves_unrelated(&before, &desired));
        Ok(())
    }

    #[test]
    fn syslog_fills_missing_server_and_preserves_existing_settings() -> Result<(), ReadError> {
        let before = json!({"services":{"remote_syslog":{
            "enabled":false,"port":5514,"proto":"tcp","mode":"local","prefix":"keep"
        }}});
        let mut desired = prepare_fields(&before, &syslog_fields())?;
        let mut expected = before.clone();
        expected["services"]["remote_syslog"]["server"] = json!("log.example");
        expected["services"]["remote_syslog"]["enabled"] = json!(true);
        assert_eq!(desired, expected);
        assert!(preserves_unrelated(&before, &desired));
        desired["services"]["remote_syslog"]["prefix"] = json!("changed");
        assert!(!preserves_unrelated(&before, &desired));
        Ok(())
    }

    #[test]
    fn rejects_unsupported_empty_and_invalid_patches() {
        let before: Value = serde_json::from_str(include_str!(
            "../../../../tests/fixtures/tachyon/switch_config.json"
        ))
        .unwrap_or_default();
        let patch = |doc: &Value, changes| {
            prepare_fields(
                doc,
                &SafeFields {
                    changes,
                    ..SafeFields::default()
                },
            )
        };
        for changes in [
            json!({}),
            json!({"client_isolation": true}),
            json!({"https_only": true}),
            json!({"ntp":"time.example","unknown":true}),
            json!({"timezone":"UTC"}),
            json!({"timezone":"Invalid/Zone"}),
            json!({"dns":[]}),
            json!({"dns":["::1"]}),
            json!({"dns":["192.0.2.1","192.0.2.2","192.0.2.3"]}),
            json!({"syslog":null}),
        ] {
            assert!(patch(&before, changes.clone()).is_err(), "{changes}");
        }
        assert!(patch(&before, json!({"syslog":"log.example"})).is_ok());
        assert!(patch(&before, json!({"timezone":"Europe/Paris"})).is_ok());
        assert!(patch(&before, json!({"dns":["192.0.2.1"]})).is_ok());
        for doc in [
            json!({}),
            json!({"services":{"remote_syslog":false}}),
            json!({"services":{"remote_syslog":{"server":42}}}),
        ] {
            assert!(patch(&doc, json!({"syslog":"log.example"})).is_err());
        }
        let mut doc = before;
        doc["system"]["time"]["use_adv_tz"] = json!(true);
        doc["network"]["zones"]["wan"]["mode"] = json!("dhcp");
        assert!(patch(&doc, json!({"timezone":"Europe/Paris"})).is_err());
        assert!(patch(&doc, json!({"dns":["192.0.2.1"]})).is_err());
    }
}
