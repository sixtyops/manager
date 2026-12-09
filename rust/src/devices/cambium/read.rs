//! Read ePMP identity and native configuration over pinned HTTPS.

#[cfg(test)]
#[path = "read_tests.rs"]
mod tests;
#[expect(
    clippy::duplicate_mod,
    reason = "Cambium reuses the Tachyon TLS source."
)]
#[path = "../tachyon/read/tls.rs"]
mod tls;

use std::time::Duration;

use jiff::Timestamp;
use reqwest::header::{COOKIE, HeaderValue, LOCATION, SET_COOKIE};
use reqwest::{Client, RequestBuilder, Response, StatusCode};
use serde_json::{Map, Value};
use thiserror::Error;
use tokio::{
    sync::watch,
    time::{Instant, timeout, timeout_at},
};
use zeroize::Zeroizing;

use crate::read_contract::{Credential, Identity, ReadError, ReadOutcome, Role, Target};
use tls::{PinVerifier, Refusal};

const LUCI: &str = "/cgi-bin/luci";
const SESSION_PATH: &str = "/cgi-bin/luci/;stok=";
const MAX_STATUS: usize = 256 * 1024;
const MAX_EXPORT: usize = 1024 * 1024;
// Require the shared settings from the 4600 5.10.4 and 4616 5.11.1 known-good values maps.
const REQUIRED_EXPORT_SETTINGS: &[&str] = &[
    "cambiumDeviceAgentCNSURL",
    "cambiumDeviceAgentEnable",
    "cambiumDeviceAgentMGMTRoutingEnable",
    "cambiumDeviceAgentZeroTouchEnable",
    "cambiumGPSConfigPrioritizeUSB",
    "cambiumGPSConfigResetTimeout",
    "cambiumSSHServerEnable",
    "cambiumTelnetServerEnable",
    "mgmtIFEnable",
    "mgmtIFIPAddressMode",
    "mgmtIFNetmask",
    "mgmtIFVLAN",
    "mgmtVLANEnable",
    "mgmtVLANVID",
    "networkBridgeIPAddressMode",
    "networkBridgeNetmask",
    "networkLanNetmask",
    "networkMode",
    "networkWanNetmask",
    "snmpProtocolVersion",
    "snmpRemoteAccess",
    "syslogServerIPFirst",
    "syslogServerLogCLISH",
    "syslogServerLogDA",
    "syslogServerLogMask",
    "syslogServerLogToWeb",
    "syslogServerPortFirst",
    "syslogServerTypeFirst",
    "systemConfigMinAntGain",
    "systemConfigPreheatStopTemp",
    "systemConfigPreheatStopTimeout",
    "systemNtpServerIPMode",
    "wirelessDeviceCountryCode",
    "wirelessInterfaceScanFrequencyBandwidth",
    "wirelessInterfaceTDDAntennaGain",
];
type Json = Map<String, Value>;

pub struct Poll {
    pub outcome: ReadOutcome,
    /// Original export bytes. Only verified polls carry an export.
    pub native_export: Option<Zeroizing<Vec<u8>>>,
}

#[derive(Debug, Error)]
pub enum PollError {
    #[error(transparent)]
    Read(#[from] ReadError),
    #[error("account_locked")]
    AccountLocked { retry_after: Duration },
    #[error("session_limit")]
    SessionLimit { retry_after: Duration },
    #[error("password_change_required")]
    PasswordChangeRequired,
    #[error("incomplete_native_export")]
    IncompleteExport,
}

struct Session {
    stok: String,
    cookie: HeaderValue,
}

struct Radio<'a> {
    client: Client,
    base: String,
    verifier: &'a PinVerifier,
}

/// Read one ePMP device while the caller holds its poll permit.
/// Drive the future to completion so it can release the session within the deadline.
/// Defer later polls for the delay returned with a lockout or session limit.
///
/// # Errors
///
/// Returns a redacted error for transport, authentication, identity, export, or cleanup failure.
#[cfg(test)]
async fn poll(target: Target<'_>, credential: &Credential<'_>) -> Result<Poll, PollError> {
    let (_stop, mut receiver) = watch::channel(false);
    read_poll(target, credential, true, &mut receiver).await
}

pub(crate) async fn poll_status(
    target: Target<'_>,
    credential: &Credential<'_>,
    stop: &mut watch::Receiver<bool>,
) -> Result<ReadOutcome, PollError> {
    read_poll(target, credential, false, stop).await.map(
        |Poll {
             outcome,
             native_export,
         }| {
            drop(native_export);
            outcome
        },
    )
}

async fn read_poll(
    target: Target<'_>,
    credential: &Credential<'_>,
    export: bool,
    stop: &mut watch::Receiver<bool>,
) -> Result<Poll, PollError> {
    let deadline = target.deadline;
    timeout_at(deadline, async {
        let (client, verifier) = tls::client(target.approved_pin)?;
        let radio = Radio {
            client,
            base: format!("https://{}", target.address),
            verifier: &verifier,
        };
        if target.approved_pin.is_none() {
            let result = tokio::select! {
                biased;
                _ = stop.wait_for(|stopping| *stopping) => return Err(ReadError::Deadline.into()),
                result = radio.send(radio.client.head(&radio.base)) => result,
            };
            return match verifier.refusal.get() {
                Some(Refusal::Pending(pin)) => Ok(Poll {
                    outcome: ReadOutcome::TrustPending(*pin),
                    native_export: None,
                }),
                _ => Err(result.err().unwrap_or(ReadError::Tls).into()),
            };
        }

        let sku = radio
            .client
            .get(format!("{}/js/cambium_sku.js", radio.base));
        let sku = tokio::select! {
            biased;
            _ = stop.wait_for(|stopping| *stopping) => return Err(ReadError::Deadline.into()),
            sku = radio.reply(sku, MAX_STATUS) => sku?,
        };
        let (model, firmware) = fingerprint(&sku)?;
        if !model.eq_ignore_ascii_case(&target.expected.model) {
            return Err(ReadError::IdentityMismatch.into());
        }

        for retry in [false, true] {
            let reserve = (deadline.saturating_duration_since(Instant::now()) / 4)
                .min(Duration::from_secs(1));
            let read_deadline = deadline - reserve;
            let mut session = None;
            let result = tokio::select! {
                biased;
                _ = stop.wait_for(|stopping| *stopping) => Err(ReadError::Deadline.into()),
                result = timeout_at(read_deadline, async {
                    radio.login(credential, &mut session).await?;
                    let session = session.as_ref().ok_or(ReadError::Authentication)?;
                    radio.read(session, &target, model, firmware, export).await
                }) => result.unwrap_or(Err(ReadError::Deadline.into())),
            };
            let Some(session) = session else {
                return result;
            };
            let logout = radio.logout(&session);
            tokio::pin!(logout);
            let logout = tokio::select! {
                biased;
                () = async { let _ = stop.wait_for(|stopping| *stopping).await; } => {
                    let _ = timeout(Duration::from_secs(1), &mut logout).await;
                    return Err(ReadError::Deadline.into());
                }
                result = &mut logout => result,
            };
            if !retry && matches!(result, Err(PollError::Read(ReadError::SessionExpired))) {
                if !matches!(logout, Err(ReadError::SessionExpired)) {
                    logout?;
                }
                continue;
            }
            let poll = result?;
            logout?;
            return Ok(poll);
        }
        Err(ReadError::SessionExpired.into())
    })
    .await
    .map_err(|_| ReadError::Deadline)?
}

impl Radio<'_> {
    async fn send(&self, request: RequestBuilder) -> Result<Response, ReadError> {
        request
            .send()
            .await
            .map_err(|_| match self.verifier.refusal.get() {
                Some(Refusal::Changed) => ReadError::CertificateChanged,
                Some(_) => ReadError::Tls,
                None => ReadError::Transport,
            })
    }

    async fn login(
        &self,
        credential: &Credential<'_>,
        session: &mut Option<Session>,
    ) -> Result<(), PollError> {
        let login = self
            .client
            .post(format!("{}{LUCI}", self.base))
            .form(credential);
        let response = self.send(login).await?;
        let status = response.status();
        let cookie = session_cookie(&response);
        let cookie = if status.is_redirection() {
            let location = response
                .headers()
                .get(LOCATION)
                .and_then(|value| value.to_str().ok());
            let Some(stok) = location.and_then(redirect_token) else {
                if let Some(cookie) = cookie {
                    // Use the destination only to recover the token for pinned logout.
                    let stok = location
                        .and_then(|location| response.url().join(location).ok())
                        .and_then(|url| redirect_token(url.path()).map(str::to_owned));
                    let stok = match stok {
                        Some(stok) => Some(stok),
                        None => body(response, MAX_STATUS)
                            .await
                            .ok()
                            .and_then(|bytes| serde_json::from_slice::<Json>(&bytes).ok())
                            .and_then(|json| login_body_token(&json).map(str::to_owned)),
                    };
                    *session = stok.map(|stok| Session { stok, cookie });
                }
                return Err(ReadError::Redirect.into());
            };
            *session = cookie.map(|cookie| Session {
                stok: stok.to_owned(),
                cookie,
            });
            None
        } else {
            cookie
        };
        let bytes = body(response, MAX_STATUS).await?;
        let json = serde_json::from_slice::<Json>(&bytes).ok();
        if !status.is_redirection() {
            let stok = json.as_ref().and_then(login_body_token);
            *session = stok.zip(cookie).map(|(stok, cookie)| Session {
                stok: stok.to_owned(),
                cookie,
            });
        }
        if let Some(error) = login_refusal(&bytes, json.as_ref()) {
            return Err(error);
        }
        if status == StatusCode::OK || status.is_redirection() {
            Ok(())
        } else {
            Err(ReadError::Authentication.into())
        }
    }

    async fn reply(
        &self,
        request: RequestBuilder,
        limit: usize,
    ) -> Result<Zeroizing<Vec<u8>>, ReadError> {
        let response = self.send(request).await?;
        match response.status() {
            StatusCode::OK => body(response, limit).await,
            StatusCode::UNAUTHORIZED => Err(ReadError::SessionExpired),
            status if status.is_redirection() => Err(ReadError::Redirect),
            _ => Err(ReadError::InvalidResponse),
        }
    }

    fn post(&self, session: &Session, endpoint: &str) -> RequestBuilder {
        self.client
            .post(format!(
                "{}{SESSION_PATH}{}/admin/{endpoint}",
                self.base, session.stok
            ))
            .header(COOKIE, session.cookie.clone())
    }

    async fn logout(&self, session: &Session) -> Result<(), ReadError> {
        let bytes = self
            .reply(self.post(session, "logout").body(""), MAX_STATUS)
            .await?;
        let reply = json_reply(&bytes)?;
        if flag(reply.get("success"), 1) {
            Ok(())
        } else {
            Err(ReadError::InvalidResponse)
        }
    }

    async fn read(
        &self,
        session: &Session,
        target: &Target<'_>,
        model: &str,
        firmware: &str,
        export: bool,
    ) -> Result<Poll, PollError> {
        let request = self
            .post(session, "get_param")
            .form(&[("act", "config_regular"), ("debug", "true")]);
        let bytes = self.reply(request, MAX_STATUS).await?;
        let status = json_reply(&bytes)?;
        if !flag(status.get("success"), 1) {
            return Err(ReadError::InvalidResponse.into());
        }
        let props = property_map(&status, "device_props").ok_or(ReadError::InvalidResponse)?;
        let serial = string(props, "cambiumDeviceSerialNumber");
        let system_serial = string(props, "systemConfigSerialNumber");
        let serial = serial
            .or(system_serial)
            .ok_or(ReadError::IdentityMismatch)?;
        let role = radio_role(props).ok_or(ReadError::IdentityMismatch)?;
        if role != target.expected.role
            || system_serial.is_some_and(|other| other != serial)
            || target
                .expected
                .verified_serial
                .as_deref()
                .is_some_and(|verified| verified != serial)
            || string(props, "cambiumCurrentuImageVersion") != Some(firmware)
        {
            return Err(ReadError::IdentityMismatch.into());
        }

        let native_export = if export {
            Some(self.read_export(session, props, role).await?)
        } else {
            None
        };
        Ok(Poll {
            outcome: ReadOutcome::Verified {
                identity: Identity {
                    model: model.to_owned(),
                    serial: serial.to_owned(),
                    role,
                    firmware: firmware.to_owned(),
                },
                observed_at: Timestamp::now(),
            },
            native_export,
        })
    }

    async fn read_export(
        &self,
        session: &Session,
        props: &Json,
        role: Role,
    ) -> Result<Zeroizing<Vec<u8>>, PollError> {
        let request = self
            .post(session, "config_export")
            .form(&[("opts", "json")]);
        let native_export = self.reply(request, MAX_EXPORT).await?;
        let export = json_reply(&native_export)?;
        let exported = property_map(&export, "device_props").ok_or(PollError::IncompleteExport)?;
        if export
            .get("success")
            .is_some_and(|value| !flag(Some(value), 1))
            || property_map(&export, "template_props").is_none()
            || REQUIRED_EXPORT_SETTINGS.iter().any(|key| {
                !matches!(
                    exported.get(*key),
                    Some(Value::String(_) | Value::Number(_))
                )
            })
            || radio_role(exported) != Some(role)
            || props
                .get("systemConfigDeviceName")
                .is_some_and(|name| exported.get("systemConfigDeviceName") != Some(name))
        {
            return Err(PollError::IncompleteExport);
        }
        Ok(native_export)
    }
}

fn login_refusal(bytes: &[u8], json: Option<&Json>) -> Option<PollError> {
    let html = String::from_utf8_lossy(bytes);
    let message = match json {
        Some(fields) => string(fields, "msg").unwrap_or_default(),
        None => &html,
    }
    .to_ascii_lowercase();
    if message.contains("max_user_number_reached") {
        return Some(PollError::SessionLimit {
            retry_after: Duration::from_secs(60),
        });
    }
    if let Some((_, timer)) = message.split_once("account is locked") {
        let minutes = lockout_minutes(timer).unwrap_or(1).max(1);
        return Some(PollError::AccountLocked {
            retry_after: Duration::from_secs(u64::from(minutes) * 60),
        });
    }
    if json.map_or_else(|| password_change_message(&message), password_change_fields) {
        return Some(PollError::PasswordChangeRequired);
    }
    json.filter(|fields| flag(fields.get("success"), 0) || flag(fields.get("statusCode"), 401))
        .map(|_| ReadError::Authentication.into())
}

fn lockout_minutes(timer: &str) -> Option<u32> {
    timer.match_indices("minute").find_map(|(index, marker)| {
        let after = &timer[index + marker.len()..];
        if !after
            .strip_prefix('s')
            .unwrap_or(after)
            .trim_start()
            .starts_with("left")
        {
            return None;
        }
        let before = timer[..index].trim_end();
        let digits = before.rsplit(|ch: char| !ch.is_ascii_digit()).next()?;
        digits.parse().ok()
    })
}

fn password_change_message(message: &str) -> bool {
    let message = message.to_ascii_lowercase();
    [
        "password_change_required",
        "must change password",
        "change your password",
        "password must be changed",
        "password_expired",
        "changepassword",
        "newpasswordrequired",
    ]
    .iter()
    .any(|marker| message.contains(marker))
}

fn password_change_fields(fields: &Json) -> bool {
    fields.iter().any(|(key, value)| {
        if key == "stok" {
            return false;
        }
        let is_flag = [
            "changePassword",
            "newPasswordRequired",
            "password_change_required",
            "password_expired",
        ]
        .iter()
        .any(|name| key.eq_ignore_ascii_case(name));
        (is_flag
            && (value.as_bool() == Some(true)
                || flag(Some(value), 1)
                || value.as_str().is_some_and(|text| {
                    ["true", "yes", "on", "1"]
                        .iter()
                        .any(|flag| text.trim().eq_ignore_ascii_case(flag))
                })))
            || password_change_value(value)
    })
}

fn password_change_value(value: &Value) -> bool {
    match value {
        Value::String(text) => password_change_message(text),
        Value::Object(fields) => password_change_fields(fields),
        Value::Array(values) => values.iter().any(password_change_value),
        _ => false,
    }
}

fn redirect_token(path: &str) -> Option<&str> {
    let path = path.strip_prefix(SESSION_PATH)?;
    path.strip_suffix("/admin")
        .or_else(|| path.strip_suffix("/admin/"))
        .filter(|token| safe_token(token))
}

fn login_body_token(fields: &Json) -> Option<&str> {
    fields
        .get("stok")?
        .as_str()
        .filter(|token| safe_token(token))
}

fn safe_token(token: &str) -> bool {
    !token.is_empty()
        && token.len() <= 128
        && token
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_'))
}

fn safe_cookie_name(name: &str) -> bool {
    name.strip_prefix("sysauth_").is_some_and(|suffix| {
        !suffix.is_empty()
            && suffix.len() <= 128
            && suffix
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b'-' | b'_'))
    })
}

fn session_cookie(response: &Response) -> Option<HeaderValue> {
    let mut cookies = response.headers().get_all(SET_COOKIE).iter().filter_map(|value| {
        let pair = value.to_str().ok()?.split(';').next()?;
        let (name, value) = pair.split_once('=')?;
        if !safe_cookie_name(name) || value.is_empty()
            || !value.bytes().all(|byte| matches!(byte, b'!' | b'#'..=b'+' | b'-'..=b':' | b'<'..=b'[' | b']'..=b'~'))
        {
            return None;
        }
        let mut cookie = HeaderValue::from_str(pair).ok()?;
        cookie.set_sensitive(true);
        Some(cookie)
    });
    let cookie = cookies.next()?;
    cookies.next().is_none().then_some(cookie)
}

async fn body(mut response: Response, limit: usize) -> Result<Zeroizing<Vec<u8>>, ReadError> {
    if response
        .content_length()
        .is_some_and(|len| len > limit as u64)
    {
        return Err(ReadError::ResponseTooLarge);
    }
    let mut bytes = Zeroizing::new(Vec::new());
    while let Some(chunk) = response.chunk().await.map_err(|_| ReadError::Transport)? {
        if chunk.len() > limit - bytes.len() {
            return Err(ReadError::ResponseTooLarge);
        }
        bytes.extend_from_slice(&chunk);
    }
    Ok(bytes)
}

fn json_reply(bytes: &[u8]) -> Result<Json, ReadError> {
    let json: Json = serde_json::from_slice(bytes).map_err(|_| ReadError::InvalidResponse)?;
    if flag(json.get("statusCode"), 401) {
        return Err(ReadError::SessionExpired);
    }
    Ok(json)
}

fn property_map<'a>(json: &'a Json, name: &str) -> Option<&'a Json> {
    json.get(name)?
        .as_object()
        .filter(|props| !props.is_empty())
}

fn string<'a>(props: &'a Json, key: &str) -> Option<&'a str> {
    props
        .get(key)?
        .as_str()
        .map(str::trim)
        .filter(|value| !value.is_empty())
}

fn flag(value: Option<&Value>, expected: u64) -> bool {
    value.and_then(|value| value.as_u64().or_else(|| value.as_str()?.parse().ok()))
        == Some(expected)
}

fn radio_role(props: &Json) -> Option<Role> {
    if !flag(props.get("wirelessInterfaceProtocolMode"), 1) {
        return None;
    }
    let mode = props.get("wirelessInterfaceMode");
    let ptp = props.get("wirelessInterfacePTPMode");
    match (flag(mode, 1), flag(mode, 2), flag(ptp, 0), flag(ptp, 1)) {
        (true, false, true, false) => Some(Role::Ap),
        (false, true, false, true) => Some(Role::Cpe),
        _ => None,
    }
}

fn fingerprint(bytes: &[u8]) -> Result<(&str, &str), ReadError> {
    let script = std::str::from_utf8(bytes).map_err(|_| ReadError::InvalidResponse)?;
    let (mut model, mut firmware) = (None, None);
    for statement in script.split(';') {
        let Some((key, value)) = statement.split_once('=') else {
            continue;
        };
        match key.trim() {
            "window.sku" if model.is_none() => {
                model = Some(match value.trim() {
                    "53264" => "ePMP 4600",
                    "53560" => "ePMP 4616",
                    _ => return Err(ReadError::IdentityMismatch),
                });
            }
            "window.cambiumFWVersion" if firmware.is_none() => {
                let value = value.trim();
                firmware = value
                    .strip_prefix('\'')
                    .and_then(|value| value.strip_suffix('\''))
                    .or_else(|| {
                        value
                            .strip_prefix('"')
                            .and_then(|value| value.strip_suffix('"'))
                    })
                    .and_then(|value| value.strip_prefix("Version "));
                if firmware.is_none() {
                    return Err(ReadError::InvalidResponse);
                }
            }
            "window.sku" | "window.cambiumFWVersion" => return Err(ReadError::InvalidResponse),
            _ => (),
        }
    }
    let firmware = firmware.ok_or(ReadError::InvalidResponse)?;
    if firmware.split('.').count() < 3
        || !firmware
            .split('.')
            .all(|part| !part.is_empty() && part.bytes().all(|byte| byte.is_ascii_digit()))
    {
        return Err(ReadError::InvalidResponse);
    }
    Ok((model.ok_or(ReadError::IdentityMismatch)?, firmware))
}
