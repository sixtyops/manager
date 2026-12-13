//! Read Ubiquiti Wave identity and native configuration over pinned HTTPS.

#[expect(
    clippy::duplicate_mod,
    reason = "Wave reuses the Tachyon TLS source in the Manager build."
)]
#[allow(
    unfulfilled_lint_expectations,
    reason = "The standalone Wave reader contract test compiles without the Tachyon reader."
)]
#[path = "../tachyon/read/tls.rs"]
mod tls;

use std::time::Duration;

use jiff::Timestamp;
use reqwest::header::{CONTENT_TYPE, HeaderValue};
use reqwest::{Client, RequestBuilder, Response, StatusCode};
use serde::Deserialize;
use serde::de::DeserializeOwned;
use serde_json::{Map, Value};
use thiserror::Error;
use tokio::time::{Instant, timeout_at};

use crate::read_contract::{
    Credential, ExpectedIdentity, Fingerprint, Identity, ReadError, Role, Target,
};
use tls::{PinVerifier, Refusal};

const TOKEN: &str = "x-auth-token";
const MAX_BODY: usize = 1024 * 1024;
const LOGOUT_BUDGET: Duration = Duration::from_millis(250);

pub enum WaveReadOutcome {
    TrustPending(Fingerprint),
    Verified {
        identity: Identity,
        observed_at: Timestamp,
        /// The original export bytes. Handle as secret data.
        native_export: Vec<u8>,
    },
}

#[derive(Debug, Error)]
pub enum WaveReadError {
    #[error(transparent)]
    Read(#[from] ReadError),
    #[error("password_change_required")]
    PasswordChangeRequired,
    #[error("account_locked")]
    AccountLocked,
    #[error("login_limited")]
    LoginLimited,
    #[error("logout_failed")]
    LogoutFailed,
}

type Result<T> = std::result::Result<T, WaveReadError>;

#[derive(Deserialize)]
struct Device<T> {
    identification: T,
}

#[derive(Deserialize)]
struct Model {
    family: String,
    model: String,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Running {
    #[serde(flatten)]
    model: Model,
    serial_number: String,
    firmware_version: String,
}

#[derive(Deserialize)]
struct Export {
    // Both roles require these four sections. The radio flags determine the role.
    system: System,
    wireless: Wireless,
    #[serde(rename = "network")]
    _network: Map<String, Value>,
    #[serde(rename = "services")]
    _services: Map<String, Value>,
}

#[derive(Deserialize)]
struct System {
    hostname: String,
}

#[derive(Deserialize)]
struct Wireless {
    interfaces: Vec<Interface>,
}

#[derive(Deserialize, Default)]
#[serde(default, rename_all = "camelCase")]
struct ProtocolStatus {
    status_code: Option<u16>,
    error: u16,
    password_change_required: bool,
    must_change_password: bool,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct LogoutStatus {
    status_code: Option<u16>,
    error: Option<u16>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Interface {
    ap_mode: bool,
    ptp_mode: bool,
}

struct Reader<'a> {
    client: Client,
    base: String,
    verifier: &'a PinVerifier,
    work_deadline: Instant,
    deadline: Instant,
}

/// Poll one Wave endpoint. Hold the device's poll permit until this call returns.
/// Keep the future alive through its deadline so it can log out. Cancellation
/// discards the local token and leaves the device to expire the session.
///
/// # Errors
///
/// Returns a safe error code if trust, authentication, identity, export
/// validation, logout or the deadline prevents a verified read.
pub async fn poll(target: Target<'_>, credential: &Credential<'_>) -> Result<WaveReadOutcome> {
    let remaining = target.deadline.saturating_duration_since(Instant::now());
    if remaining.is_zero() {
        return Err(ReadError::Deadline.into());
    }
    let (client, verifier) = tls::client(target.approved_pin)?;
    let reader = Reader {
        client,
        base: format!("https://{}/api/v1.0", target.address),
        verifier: &verifier,
        work_deadline: target.deadline - LOGOUT_BUDGET.min(remaining / 4),
        deadline: target.deadline,
    };
    if target.approved_pin.is_none() {
        let result = reader.send(reader.client.head(&reader.base)).await;
        return match verifier.refusal.get() {
            Some(Refusal::Pending(pin)) => Ok(WaveReadOutcome::TrustPending(*pin)),
            _ => Err(result.err().unwrap_or_else(|| ReadError::Tls.into())),
        };
    }

    let (model, _) = reader.get::<Device<Model>>("/public/device", None).await?;
    verify_model(&model.identification, target.expected)?;
    match reader.session(credential, target.expected).await {
        Err(WaveReadError::Read(ReadError::SessionExpired)) => {
            reader.session(credential, target.expected).await
        }
        result => result,
    }
}

impl Reader<'_> {
    async fn session(
        &self,
        credential: &Credential<'_>,
        expected: &ExpectedIdentity,
    ) -> Result<WaveReadOutcome> {
        let payload = serde_json::to_vec(credential).map_err(|_| ReadError::Authentication)?;
        let reply = self
            .send(
                self.client
                    .post(self.url("/user/login"))
                    .header(CONTENT_TYPE, "application/json")
                    .body(payload),
            )
            .await?;
        let token = reply
            .headers()
            .get(TOKEN)
            .filter(|value| !value.is_empty())
            .cloned()
            .map(|mut value| {
                value.set_sensitive(true);
                value
            });
        let result = async {
            Self::json(reply, false, self.work_deadline).await?;
            self.read(token.as_ref().ok_or(ReadError::Authentication)?, expected)
                .await
        }
        .await;
        let logout = if let Some(token) = token {
            self.logout(token).await
        } else {
            Ok(())
        };
        match result {
            Ok(outcome) => logout.map(|()| outcome),
            Err(error @ WaveReadError::Read(ReadError::SessionExpired)) => logout.and(Err(error)),
            Err(error) => Err(error),
        }
    }

    async fn read(
        &self,
        token: &HeaderValue,
        expected: &ExpectedIdentity,
    ) -> Result<WaveReadOutcome> {
        let (device, _) = self.get::<Device<Running>>("/device", Some(token)).await?;
        let running = device.identification;
        verify_model(&running.model, expected)?;
        if running.serial_number.trim().is_empty()
            || running.firmware_version.trim().is_empty()
            || expected
                .verified_serial
                .as_ref()
                .is_some_and(|serial| serial != &running.serial_number)
        {
            return Err(ReadError::IdentityMismatch.into());
        }

        let (export, native_export) = self
            .get::<Export>("/system/airos/configuration", Some(token))
            .await?;
        let interfaces = &export.wireless.interfaces;
        let first = interfaces.first().ok_or(ReadError::InvalidResponse)?;
        if export.system.hostname.trim().is_empty()
            || interfaces
                .iter()
                .any(|interface| interface.ptp_mode || interface.ap_mode != first.ap_mode)
        {
            return Err(ReadError::InvalidResponse.into());
        }
        let role = if first.ap_mode { Role::Ap } else { Role::Cpe };
        if !expected.model.eq_ignore_ascii_case("unknown") && role != expected.role {
            return Err(ReadError::IdentityMismatch.into());
        }

        Ok(WaveReadOutcome::Verified {
            identity: Identity {
                model: running.model.model,
                serial: running.serial_number,
                role,
                firmware: running.firmware_version,
                interface_macs: Vec::new(),
                peers: None,
            },
            observed_at: Timestamp::now(),
            native_export,
        })
    }

    async fn get<T: DeserializeOwned>(
        &self,
        path: &str,
        token: Option<&HeaderValue>,
    ) -> Result<(T, Vec<u8>)> {
        let mut request = self.client.get(self.url(path));
        if let Some(token) = token {
            request = request.header(TOKEN, token.clone());
        }
        let response = self.send(request).await?;
        let bytes = Self::json(response, token.is_some(), self.work_deadline).await?;
        let parsed = serde_json::from_slice(&bytes).map_err(|_| ReadError::InvalidResponse)?;
        Ok((parsed, bytes))
    }

    fn url(&self, path: &str) -> String {
        format!("{}{path}", self.base)
    }

    async fn send(&self, request: RequestBuilder) -> Result<Response> {
        if Instant::now() >= self.work_deadline {
            return Err(ReadError::Deadline.into());
        }
        timeout_at(self.work_deadline, request.send())
            .await
            .map_err(|_| ReadError::Deadline)?
            .map_err(|_| {
                match self.verifier.refusal.get() {
                    Some(Refusal::Changed) => ReadError::CertificateChanged,
                    Some(_) => ReadError::Tls,
                    None => ReadError::Transport,
                }
                .into()
            })
    }

    async fn json(response: Response, authenticated: bool, deadline: Instant) -> Result<Vec<u8>> {
        if response.status().is_redirection() {
            return Err(ReadError::Redirect.into());
        }
        check_status(response.status().as_u16(), authenticated)?;
        let invalid = if authenticated {
            ReadError::InvalidResponse
        } else {
            ReadError::Authentication
        };
        let bytes = Self::body(response, deadline).await?;
        let status: ProtocolStatus = parse_json_object(&bytes).ok_or(invalid)?;
        if !authenticated && (status.password_change_required || status.must_change_password) {
            return Err(WaveReadError::PasswordChangeRequired);
        }
        check_status(status.status_code.unwrap_or(200), authenticated)?;
        if status.error != 0 {
            return Err(ReadError::Authentication.into());
        }
        Ok(bytes)
    }

    async fn body(mut response: Response, deadline: Instant) -> Result<Vec<u8>> {
        let bytes = timeout_at(deadline, async {
            if response
                .content_length()
                .is_some_and(|len| len > MAX_BODY as u64)
            {
                return Err(ReadError::ResponseTooLarge);
            }
            let mut bytes = Vec::new();
            while let Some(chunk) = response.chunk().await.map_err(|_| ReadError::Transport)? {
                if chunk.len() > MAX_BODY - bytes.len() {
                    return Err(ReadError::ResponseTooLarge);
                }
                bytes.extend_from_slice(&chunk);
            }
            Ok(bytes)
        })
        .await
        .map_err(|_| ReadError::Deadline)??;
        Ok(bytes)
    }

    async fn logout(&self, token: HeaderValue) -> Result<()> {
        let deadline = self.deadline.min(Instant::now() + LOGOUT_BUDGET);
        let request = self
            .client
            .post(self.url("/user/logout"))
            .header(TOKEN, token)
            .body("");
        let response = timeout_at(deadline, request.send())
            .await
            .map_err(|_| ReadError::Deadline)?
            .map_err(|_| WaveReadError::LogoutFailed)?;
        match response.status() {
            StatusCode::NO_CONTENT | StatusCode::UNAUTHORIZED => Ok(()),
            StatusCode::OK => {
                let bytes = Self::body(response, deadline)
                    .await
                    .map_err(|_| WaveReadError::LogoutFailed)?;
                let status: LogoutStatus =
                    parse_json_object(&bytes).ok_or(WaveReadError::LogoutFailed)?;
                match (status.status_code, status.error) {
                    (Some(401), _) | (Some(200), None | Some(0)) | (None, Some(0)) => Ok(()),
                    _ => Err(WaveReadError::LogoutFailed),
                }
            }
            _ => Err(WaveReadError::LogoutFailed),
        }
    }
}

fn parse_json_object<T: DeserializeOwned>(bytes: &[u8]) -> Option<T> {
    if bytes.iter().find(|byte| !byte.is_ascii_whitespace()) != Some(&b'{') {
        return None;
    }
    serde_json::from_slice(bytes).ok()
}

#[cfg(test)]
/// Build a client pinned to a reader test certificate.
///
/// # Errors
/// Returns an error if the test certificate cannot configure the TLS client.
pub fn test_client(pin: Fingerprint) -> Result<Client> {
    Ok(tls::client(Some(pin))?.0)
}

fn verify_model(observed: &Model, expected: &ExpectedIdentity) -> Result<()> {
    if !observed.family.eq_ignore_ascii_case("wave")
        || (!expected.model.eq_ignore_ascii_case("unknown")
            && !observed.model.eq_ignore_ascii_case(&expected.model))
        || observed.model.trim().is_empty()
    {
        return Err(ReadError::IdentityMismatch.into());
    }
    Ok(())
}

fn check_status(status: u16, authenticated: bool) -> Result<()> {
    match status {
        200 => Ok(()),
        401 if authenticated => Err(ReadError::SessionExpired.into()),
        401 | 403 => Err(ReadError::Authentication.into()),
        423 => Err(WaveReadError::AccountLocked),
        429 => Err(WaveReadError::LoginLimited),
        _ => Err(ReadError::InvalidResponse.into()),
    }
}
