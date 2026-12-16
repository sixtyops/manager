//! Read ePMP identity and native configuration over pinned HTTPS.

#[expect(
    dead_code,
    reason = "B7b vendor decisions connect to the B7a engine in part 3."
)]
#[cfg(test)]
#[path = "firmware.rs"]
mod firmware;
#[cfg(test)]
#[path = "read_tests.rs"]
mod tests;
use crate::read_contract::tls;

#[path = "diagnostics.rs"]
mod diagnostics;
#[path = "login.rs"]
mod login;
#[path = "peers.rs"]
mod peers;
#[path = "sku.rs"]
mod sku;

use diagnostics::{discovered, rejected};
use login::{login_body_token, login_refusal, redirect_token, session_cookie};
use sku::{Generation, HwModel, fingerprint, version_core};
use std::time::Duration;

use jiff::Timestamp;
use reqwest::header::{CONTENT_LENGTH, COOKIE, HeaderValue, LOCATION};
use reqwest::{Client, RequestBuilder, Response, StatusCode};
use serde_json::{Map, Value};
use thiserror::Error;
use tokio::time::{Instant, timeout_at};
use zeroize::Zeroizing;

use crate::read_contract::{
    AssociatedPeer, Credential, Identity, ReadError, ReadOutcome, Role, Target,
};
use tls::{PinVerifier, Refusal};

const LUCI: &str = "/cgi-bin/luci";
const SESSION_PATH: &str = "/cgi-bin/luci/;stok=";
const MAX_STATUS: usize = 256 * 1024;
const MAX_EXPORT: usize = 1024 * 1024;
// Require the shared settings from the 4600 5.10.4, 4616 5.11.1 and Force 300-25 5.11.1
// known-good values maps. AX exports also carry `AX_EXPORT_SETTINGS`.
const REQUIRED_EXPORT_SETTINGS: &[&str] = &[
    "cambiumDeviceAgentCNSURL",
    "cambiumDeviceAgentEnable",
    "cambiumDeviceAgentMGMTRoutingEnable",
    "cambiumDeviceAgentZeroTouchEnable",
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
const AX_EXPORT_SETTINGS: [&str; 1] = ["cambiumGPSConfigPrioritizeUSB"];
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
pub async fn poll(target: Target<'_>, credential: &Credential<'_>) -> Result<Poll, PollError> {
    let deadline = target.deadline;
    timeout_at(deadline, async {
        let (client, verifier) = tls::client(target.approved_pin)?;
        let radio = Radio {
            client,
            base: format!("https://{}", target.address),
            verifier: &verifier,
        };
        if target.approved_pin.is_none() {
            let result = radio.send(radio.client.head(&radio.base)).await;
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
        let sku = radio.reply("sku", sku, MAX_STATUS).await?;
        let (sku, generation, firmware) =
            fingerprint(&sku).inspect_err(|_| rejected("sku", Some(StatusCode::OK), None))?;
        let discovery = target.expected.model.eq_ignore_ascii_case("unknown");
        if !discovery
            && !generation
                .model()
                .eq_ignore_ascii_case(&target.expected.model)
        {
            rejected("model", Some(StatusCode::OK), None);
            return Err(ReadError::IdentityMismatch.into());
        }

        for retry in [false, true] {
            let reserve = (deadline.saturating_duration_since(Instant::now()) / 4)
                .min(Duration::from_secs(1));
            let read_deadline = deadline - reserve;
            let mut session = None;
            let result = timeout_at(read_deadline, async {
                radio.login(credential, &mut session).await?;
                let session = session.as_ref().ok_or(ReadError::Authentication)?;
                radio
                    .read(session, &target, (sku, generation), firmware)
                    .await
            })
            .await
            .unwrap_or(Err(ReadError::Deadline.into()));
            let Some(session) = session else {
                return result;
            };
            let logout = radio.logout(&session).await;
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
        let response = self
            .send(login)
            .await
            .inspect_err(|_| rejected("login", None, None))?;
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
                rejected("login", Some(status), None);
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
        let bytes = body(response, MAX_STATUS)
            .await
            .inspect_err(|_| rejected("login", Some(status), None))?;
        let json = serde_json::from_slice::<Json>(&bytes).ok();
        if !status.is_redirection() {
            let stok = json.as_ref().and_then(login_body_token);
            *session = stok.zip(cookie).map(|(stok, cookie)| Session {
                stok: stok.to_owned(),
                cookie,
            });
        }
        if let Some(error) = login_refusal(&bytes, json.as_ref()) {
            rejected("login", Some(status), json.as_ref());
            return Err(error);
        }
        if (status == StatusCode::OK || status.is_redirection()) && session.is_some() {
            Ok(())
        } else {
            rejected("login", Some(status), json.as_ref());
            Err(ReadError::Authentication.into())
        }
    }

    async fn reply(
        &self,
        step: &'static str,
        request: RequestBuilder,
        limit: usize,
    ) -> Result<Zeroizing<Vec<u8>>, ReadError> {
        let response = self
            .send(request)
            .await
            .inspect_err(|_| rejected(step, None, None))?;
        let status = response.status();
        match status {
            StatusCode::OK => body(response, limit).await,
            StatusCode::UNAUTHORIZED => Err(ReadError::SessionExpired),
            status if status.is_redirection() => Err(ReadError::Redirect),
            _ => Err(ReadError::InvalidResponse),
        }
        .inspect_err(|_| rejected(step, Some(status), None))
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
            .reply(
                "logout",
                // ePMP 4.x answers an empty POST without a length with 411.
                self.post(session, "logout")
                    .header(CONTENT_LENGTH, "0")
                    .body(""),
                MAX_STATUS,
            )
            .await?;
        let reply = json_reply("logout", &bytes)?;
        // ePMP 4.6.2 answers success 0 and keeps the session. Fail closed.
        if flag(reply.get("success"), 1) {
            Ok(())
        } else {
            rejected("logout", Some(StatusCode::OK), Some(&reply));
            Err(ReadError::InvalidResponse)
        }
    }

    async fn read(
        &self,
        session: &Session,
        target: &Target<'_>,
        (sku, generation): (u32, Generation),
        firmware: &str,
    ) -> Result<Poll, PollError> {
        let request = self
            .post(session, "get_param")
            .form(&[("act", "config_regular"), ("debug", "true")]);
        let bytes = self.reply("config_regular", request, MAX_STATUS).await?;
        let status = json_reply("config_regular", &bytes)?;
        let discovery = target.expected.model.eq_ignore_ascii_case("unknown");
        // Older firmware can keep the serial out of config_regular. Read act=status for it.
        let runtime = if discovery
            || property_map(&status, "device_props").is_none_or(|props| serial(props).is_none())
        {
            let request = self
                .post(session, "get_param")
                .form(&[("act", "status"), ("debug", "true")]);
            let bytes = self.reply("status", request, MAX_STATUS).await?;
            Some(json_reply("status", &bytes)?)
        } else {
            None
        };
        let runtime_props = runtime
            .as_ref()
            .filter(|json| flag(json.get("success"), 1))
            .and_then(|json| property_map(json, "device_props"));
        let generation = match HwModel::from_name(
            property_map(&status, "device_props").and_then(|props| string(props, "cambiumHWModel")),
        ) {
            HwModel::Generation(found) => found,
            HwModel::Unknown => generation,
            HwModel::Legacy => {
                tracing::warn!(
                    reason = "unsupported_generation",
                    "cambium.identity_rejected"
                );
                rejected("identity", Some(StatusCode::OK), Some(&status));
                return Err(ReadError::IdentityMismatch.into());
            }
        };
        if discovery {
            discovered(sku, generation.model(), firmware, &status, runtime_props);
        } else if !generation
            .model()
            .eq_ignore_ascii_case(&target.expected.model)
        {
            tracing::warn!(reason = "generation_changed", "cambium.identity_rejected");
            rejected("identity", Some(StatusCode::OK), Some(&status));
            return Err(ReadError::IdentityMismatch.into());
        }
        let (props, serial, role) = identity(&status, runtime_props, target, firmware)
            .inspect_err(|_| rejected("identity", Some(StatusCode::OK), Some(&status)))?;
        let request = self
            .post(session, "config_export")
            .form(&[("opts", "json")]);
        let native_export = self.reply("config_export", request, MAX_EXPORT).await?;
        let export = json_reply("config_export", &native_export)?;
        validate_export(&export, props, role, generation)
            .inspect_err(|_| rejected("config_export", Some(StatusCode::OK), Some(&export)))?;
        let peers = if role == Role::Ap {
            self.connected(session, &status, props).await?
        } else {
            None
        };
        Ok(Poll {
            outcome: ReadOutcome::Verified {
                identity: Identity {
                    model: generation.model().to_owned(),
                    serial: serial.to_owned(),
                    role,
                    firmware: firmware.to_owned(),
                    interface_macs: Vec::new(),
                    peers,
                },
                observed_at: Timestamp::now(),
            },
            native_export: Some(native_export),
        })
    }

    async fn connected(
        &self,
        session: &Session,
        config: &Json,
        props: &Json,
    ) -> Result<Option<Vec<AssociatedPeer>>, ReadError> {
        let status;
        let document = if peers::has_table(props) {
            config
        } else {
            let request = self
                .post(session, "get_param")
                .form(&[("act", "status"), ("debug", "true")]);
            let bytes = self.reply("peers", request, MAX_STATUS).await?;
            status = json_reply("peers", &bytes)?;
            &status
        };
        let peers = property_map(document, "device_props")
            .filter(|_| flag(document.get("success"), 1))
            .and_then(peers::parse);
        if peers.is_none() {
            rejected("peers", Some(StatusCode::OK), Some(document));
        }
        Ok(peers)
    }
}

fn serial(props: &Json) -> Option<&str> {
    string(props, "cambiumDeviceSerialNumber")
        .or_else(|| string(props, "systemConfigSerialNumber"))
        .or_else(|| string(props, "cambiumEPMPMSN"))
}

fn identity<'a>(
    status: &'a Json,
    runtime: Option<&'a Json>,
    target: &Target<'_>,
    firmware: &str,
) -> Result<(&'a Json, &'a str, Role), PollError> {
    let mismatch = |reason: &'static str| {
        tracing::warn!(reason, "cambium.identity_rejected");
        PollError::from(ReadError::IdentityMismatch)
    };
    if !flag(status.get("success"), 1) {
        return Err(ReadError::InvalidResponse.into());
    }
    let props = property_map(status, "device_props").ok_or(ReadError::InvalidResponse)?;
    let serial = string(props, "cambiumDeviceSerialNumber");
    let system_serial = string(props, "systemConfigSerialNumber");
    let serial = serial
        .or(system_serial)
        .or_else(|| string(props, "cambiumEPMPMSN"))
        .or_else(|| {
            runtime.and_then(|props| {
                string(props, "cambiumDeviceSerialNumber")
                    .or_else(|| string(props, "cambiumEPMPMSN"))
                    .or_else(|| string(props, "cambiumESN"))
            })
        })
        .ok_or_else(|| {
            mismatch(if runtime.is_some() {
                "no_serial"
            } else {
                "no_serial_no_runtime"
            })
        })?;
    let role = radio_role(props).ok_or_else(|| mismatch("role_unknown"))?;
    if !target.expected.model.eq_ignore_ascii_case("unknown") && role != target.expected.role {
        return Err(mismatch("role_changed"));
    }
    if system_serial.is_some_and(|other| other != serial) {
        return Err(mismatch("serial_conflict"));
    }
    if target
        .expected
        .verified_serial
        .as_deref()
        .is_some_and(|verified| verified != serial)
    {
        return Err(mismatch("serial_changed"));
    }
    let running = string(props, "cambiumCurrentuImageVersion");
    if running.and_then(version_core) != version_core(firmware) {
        return Err(mismatch(match running {
            None => "firmware_missing",
            Some(value) if version_core(value).is_none() => "firmware_unparsed",
            Some(_) => "firmware_differs",
        }));
    }

    Ok((props, serial, role))
}

fn validate_export(
    export: &Json,
    props: &Json,
    role: Role,
    generation: Generation,
) -> Result<(), PollError> {
    let exported = property_map(export, "device_props").ok_or(PollError::IncompleteExport)?;
    if export
        .get("success")
        .is_some_and(|value| !flag(Some(value), 1))
        || property_map(export, "template_props").is_none()
        || REQUIRED_EXPORT_SETTINGS
            .iter()
            .chain(
                AX_EXPORT_SETTINGS
                    .iter()
                    .filter(|_| generation == Generation::Ax),
            )
            .any(|key| {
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
    Ok(())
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

fn json_reply(step: &'static str, bytes: &[u8]) -> Result<Json, ReadError> {
    let json: Json = serde_json::from_slice(bytes).map_err(|_| {
        rejected(step, Some(StatusCode::OK), None);
        ReadError::InvalidResponse
    })?;
    if flag(json.get("statusCode"), 401) {
        rejected(step, Some(StatusCode::OK), Some(&json));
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
