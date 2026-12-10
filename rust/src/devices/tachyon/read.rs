//! Read authenticated Tachyon status over pinned HTTPS.

#[path = "read/tls.rs"]
mod tls;

use std::error::Error;
use std::io::{self, ErrorKind};
use std::time::Duration;

use jiff::Timestamp;
use reqwest::header::{CONTENT_TYPE, COOKIE, HeaderMap, HeaderValue, SET_COOKIE};
use reqwest::{Client, RequestBuilder, Response, StatusCode};
use serde::Deserialize;
use serde_json::{Map, Value};
use tokio::time::{Instant, sleep_until, timeout_at};

use crate::read_contract::{Credential, Identity, ReadError, ReadOutcome, Role, Target};
use tls::{PinVerifier, Refusal};

const MAX_BODY: usize = 256 * 1024;

#[derive(Deserialize)]
struct SystemStatus {
    system: System,
}

#[derive(Deserialize)]
struct System {
    model: String,
    serial: String,
    version: Version,
}

#[derive(Deserialize)]
struct Version {
    firmux: String,
}

#[derive(Deserialize)]
struct WirelessStatus {
    wireless: Wireless,
}

#[derive(Deserialize)]
struct Wireless {
    vaps: Vec<Vap>,
}

#[derive(Deserialize)]
struct Vap {
    #[serde(rename = "operationMode")]
    mode: String,
}

/// Poll one Tachyon endpoint. Hold the device's poll permit for this call.
/// Discovery stops in TLS before HTTP. Dropping the future cancels the read.
///
/// # Errors
///
/// Returns a safe error code for TLS, authentication, protocol, identity, or deadline failures.
pub async fn poll(
    target: Target<'_>,
    credential: &Credential<'_>,
) -> Result<ReadOutcome, ReadError> {
    let deadline = target.deadline;
    timeout_at(deadline, async {
        let (client, verifier) = tls::client(target.approved_pin)?;
        let base = format!("https://{}", target.address);
        if target.approved_pin.is_none() {
            let result = client.head(&base).send().await;
            return match verifier.refusal.get() {
                Some(Refusal::Pending(pin)) => Ok(ReadOutcome::TrustPending(*pin)),
                _ => Err(result
                    .err()
                    .map_or(ReadError::Tls, |err| network_error(&err, &verifier))),
            };
        }

        let (identity, ..) =
            read_session(&client, &base, credential, &verifier, &target, false).await?;
        Ok(ReadOutcome::Verified {
            identity,
            observed_at: Timestamp::now(),
        })
    })
    .await
    .map_err(|_| ReadError::Deadline)?
}

#[path = "backup.rs"]
mod backup;

#[path = "write.rs"]
mod write;

pub use write::NTP_SERVER;
pub(crate) use write::{WriteReply, prepare_ntp, read_ntp_document};

pub(crate) const fn ntp_evidence(_: &str, released: Option<&'static str>) -> Option<&'static str> {
    released
}

pub(crate) fn ntp_port_allowed(address: std::net::SocketAddr) -> bool {
    address.port() == 443
}

pub use backup::read_config;

type SessionRead = (Identity, Option<Map<String, Value>>, HeaderValue);

async fn read_session(
    client: &Client,
    base: &str,
    credential: &Credential<'_>,
    verifier: &PinVerifier,
    target: &Target<'_>,
    export: bool,
) -> Result<SessionRead, ReadError> {
    for attempt in 0..2 {
        let cookie = login(client, base, credential, verifier).await?;
        let read = async {
            let identity = read_identity(client, base, &cookie, verifier, target.deadline).await?;
            let expected = target.expected;
            if !identity.model.eq_ignore_ascii_case(&expected.model)
                || identity.role != expected.role
                || expected
                    .verified_serial
                    .as_ref()
                    .is_some_and(|serial| serial != &identity.serial)
                || identity.model.is_empty()
                || identity.serial.is_empty()
                || identity.firmware.is_empty()
            {
                return Err(ReadError::IdentityMismatch);
            }
            let config = if export {
                Some(
                    read_json(
                        client,
                        &format!("{base}/cgi.lua/config"),
                        &cookie,
                        verifier,
                        target.deadline,
                    )
                    .await?,
                )
            } else {
                None
            };
            Ok((identity, config, cookie))
        };
        match read.await {
            Err(ReadError::SessionExpired) if attempt == 0 => {}
            result => return result,
        }
    }
    Err(ReadError::SessionExpired)
}

async fn login(
    client: &Client,
    base: &str,
    credential: &Credential<'_>,
    verifier: &PinVerifier,
) -> Result<HeaderValue, ReadError> {
    let payload = serde_json::to_vec(credential).map_err(|_| ReadError::Authentication)?;
    let request = client
        .post(format!("{base}/cgi.lua/login"))
        .header(CONTENT_TYPE, "application/json")
        .body(payload);
    let (body, cookie) = reply(request, verifier, false).await?;
    if body.get("auth").and_then(Value::as_bool) == Some(false) {
        return Err(ReadError::Authentication);
    }
    cookie.ok_or(ReadError::Authentication)
}

async fn read_identity(
    client: &Client,
    base: &str,
    cookie: &HeaderValue,
    verifier: &PinVerifier,
    deadline: Instant,
) -> Result<Identity, ReadError> {
    let system: SystemStatus = status(client, base, "system", cookie, verifier, deadline).await?;
    let wireless: WirelessStatus =
        status(client, base, "wireless,zones", cookie, verifier, deadline).await?;
    let mut roles = wireless.wireless.vaps.iter().map(|vap| {
        if vap.mode.eq_ignore_ascii_case("ap") || vap.mode.eq_ignore_ascii_case("master") {
            Some(Role::Ap)
        } else if vap.mode.eq_ignore_ascii_case("sta") || vap.mode.eq_ignore_ascii_case("station") {
            Some(Role::Cpe)
        } else {
            None
        }
    });
    let role = roles.next().flatten().ok_or(ReadError::IdentityMismatch)?;
    if roles.any(|other| other != Some(role)) {
        return Err(ReadError::IdentityMismatch);
    }
    Ok(Identity {
        model: system.system.model,
        serial: system.system.serial,
        role,
        firmware: system.system.version.firmux,
    })
}

async fn status<T: serde::de::DeserializeOwned>(
    client: &Client,
    base: &str,
    kind: &str,
    cookie: &HeaderValue,
    verifier: &PinVerifier,
    deadline: Instant,
) -> Result<T, ReadError> {
    let url = format!("{base}/cgi.lua/status?type={kind}");
    read_json(client, &url, cookie, verifier, deadline).await
}

async fn read_json<T: serde::de::DeserializeOwned>(
    client: &Client,
    url: &str,
    cookie: &HeaderValue,
    verifier: &PinVerifier,
    deadline: Instant,
) -> Result<T, ReadError> {
    let mut backoff = [Duration::from_millis(200), Duration::from_millis(400)].into_iter();
    loop {
        if Instant::now() >= deadline {
            return Err(ReadError::Deadline);
        }
        let request = client.get(url).header(COOKIE, cookie.clone());
        match reply(request, verifier, true).await {
            Err(ReadError::Transport) => {
                let Some(delay) = backoff.next() else {
                    return Err(ReadError::Transport);
                };
                sleep_until((Instant::now() + delay).min(deadline)).await;
            }
            Err(error) => return Err(error),
            Ok((body, _)) => {
                return serde_json::from_value(Value::Object(body))
                    .map_err(|_| ReadError::InvalidResponse);
            }
        }
    }
}

async fn reply(
    request: RequestBuilder,
    verifier: &PinVerifier,
    authenticated: bool,
) -> Result<(Map<String, Value>, Option<HeaderValue>), ReadError> {
    let response = request
        .send()
        .await
        .map_err(|err| network_error(&err, verifier))?;
    let status = response.status();
    if status.is_redirection() {
        return Err(ReadError::Redirect);
    }
    if status == StatusCode::UNAUTHORIZED {
        return Err(auth_error(authenticated));
    }
    if status != StatusCode::OK {
        return Err(ReadError::InvalidResponse);
    }
    let cookie = if authenticated {
        None
    } else {
        token_cookie(response.headers())
    };
    let body = read_body(response, verifier).await?;
    let body: Map<String, Value> =
        serde_json::from_slice(&body).map_err(|_| ReadError::InvalidResponse)?;
    if body.get("statusCode").and_then(Value::as_u64) == Some(401) {
        return Err(auth_error(authenticated));
    }
    Ok((body, cookie))
}

async fn read_body(mut response: Response, verifier: &PinVerifier) -> Result<Vec<u8>, ReadError> {
    if response
        .content_length()
        .is_some_and(|len| len > MAX_BODY as u64)
    {
        return Err(ReadError::ResponseTooLarge);
    }
    let mut body = Vec::new();
    while let Some(chunk) = response
        .chunk()
        .await
        .map_err(|err| network_error(&err, verifier))?
    {
        if chunk.len() > MAX_BODY - body.len() {
            return Err(ReadError::ResponseTooLarge);
        }
        body.extend_from_slice(&chunk);
    }
    Ok(body)
}

fn token_cookie(headers: &HeaderMap) -> Option<HeaderValue> {
    headers.get_all(SET_COOKIE).iter().find_map(|header| {
        let pair = header.to_str().ok()?.split(';').next()?;
        let token = pair.strip_prefix("token=")?;
        if token.is_empty() {
            return None;
        }
        let mut cookie = HeaderValue::from_str(pair).ok()?;
        cookie.set_sensitive(true);
        Some(cookie)
    })
}

fn auth_error(authenticated: bool) -> ReadError {
    if authenticated {
        ReadError::SessionExpired
    } else {
        ReadError::Authentication
    }
}

fn network_error(error: &reqwest::Error, verifier: &PinVerifier) -> ReadError {
    if matches!(verifier.refusal.get(), Some(Refusal::Changed)) {
        return ReadError::CertificateChanged;
    }
    if verifier.refusal.get().is_some() {
        return ReadError::Tls;
    }
    let mut transient = error.is_timeout();
    let mut source = error.source();
    while let Some(cause) = source {
        if cause.is::<rustls::Error>() {
            return ReadError::Tls;
        }
        source = cause.source();
        if let Some(io) = cause.downcast_ref::<io::Error>() {
            if let Some(inner) = io.get_ref() {
                source = Some(inner);
            }
            transient |= matches!(
                io.kind(),
                ErrorKind::ConnectionRefused | ErrorKind::ConnectionReset | ErrorKind::TimedOut
            ) || (error.is_request() && io.kind() == ErrorKind::UnexpectedEof);
        } else if error.is_request() && source.is_none() {
            // Reqwest exposes a clean HTTP/1 close before the response as a Hyper leaf error.
            transient |= cause.to_string() == "connection closed before message completed";
        }
    }
    if transient {
        ReadError::Transport
    } else {
        ReadError::InvalidResponse
    }
}
