//! Pinned HTTPS firmware operations for Tachyon devices.

use std::path::Path;

use futures_util::StreamExt;
use reqwest::{
    Client, StatusCode,
    header::{CONTENT_TYPE, COOKIE, HeaderValue},
};
use serde::Deserialize;
use serde_json::{Map, Value};
use tokio::{
    fs::File,
    time::{Instant, timeout_at},
};
use tokio_util::io::ReaderStream;

use crate::read_contract::{Credential, ExpectedIdentity, Fingerprint, ReadError, Target};

use super::{normalize_firmux, read_session, tls};

const MAX_REPLY: usize = 256 * 1024;

/// Authenticated pinned session used for one Tachyon firmware attempt.
pub struct Session {
    client: Client,
    base: String,
    cookie: HeaderValue,
    deadline: Instant,
}

#[derive(Debug, Clone, Deserialize, PartialEq, Eq)]
pub struct BootBank {
    pub active: Bank,
    pub backup: Bank,
}

#[derive(Debug, Clone, Deserialize, PartialEq, Eq)]
pub struct Bank {
    pub bootbank: u8,
    pub firmux: String,
}

impl Session {
    /// Authenticate and verify the device identity with its approved pin and serial.
    ///
    /// # Errors
    ///
    /// Returns a safe read error if TLS, authentication, identity verification, or the deadline fails.
    pub async fn connect(
        address: std::net::SocketAddr,
        pin: Fingerprint,
        expected: &ExpectedIdentity,
        credential: &Credential<'_>,
        deadline: Instant,
    ) -> Result<(Self, crate::read_contract::Identity), ReadError> {
        timeout_at(deadline, async {
            let (client, verifier) = tls::client(Some(pin))?;
            let base = format!("https://{address}");
            let target = Target {
                address,
                approved_pin: Some(pin),
                expected,
                deadline,
            };
            let (identity, _, cookie) =
                read_session(&client, &base, credential, &verifier, &target, false).await?;
            Ok((
                Self {
                    client,
                    base,
                    cookie,
                    deadline,
                },
                identity,
            ))
        })
        .await
        .map_err(|_| ReadError::Deadline)?
    }

    /// Upload the original named image to the inactive firmware bank.
    ///
    /// # Errors
    ///
    /// Returns a safe read error if the file, request, response, or deadline fails.
    pub async fn stage(&self, path: &Path, filename: &str) -> Result<(), ReadError> {
        timeout_at(self.deadline, async {
            let file = File::open(path).await.map_err(|_| ReadError::Transport)?;
            let size = file
                .metadata()
                .await
                .map_err(|_| ReadError::Transport)?
                .len();
            let body = reqwest::Body::wrap_stream(ReaderStream::new(file));
            let part = reqwest::multipart::Part::stream_with_length(body, size)
                .file_name(filename.to_owned());
            let form = reqwest::multipart::Form::new()
                .part("fw", part)
                .text("force", "false");
            let response = self
                .client
                .put(format!("{}/cgi.lua/update", self.base))
                .header(COOKIE, self.cookie.clone())
                .multipart(form)
                .send()
                .await
                .map_err(|_| ReadError::Transport)?;
            let status = response.status();
            let body = bounded(response, MAX_REPLY).await?;
            if status != StatusCode::OK || has_error(&body) {
                return Err(ReadError::InvalidResponse);
            }
            Ok(())
        })
        .await
        .map_err(|_| ReadError::Deadline)?
    }

    /// Activate the image already staged on the device.
    ///
    /// # Errors
    ///
    /// Returns a safe read error if the request, response, or deadline fails.
    pub async fn activate(&self) -> Result<(), ReadError> {
        let body = self
            .post_json("/cgi.lua/update", br#"{"reset":false,"force":false}"#)
            .await?;
        if has_error(&body) {
            return Err(ReadError::InvalidResponse);
        }
        Ok(())
    }

    /// Request reboot into the activated bank.
    ///
    /// # Errors
    ///
    /// Returns a safe read error if the request, response, or deadline fails.
    pub async fn reboot(&self) -> Result<(), ReadError> {
        let body = self.post_json("/cgi.lua/reboot", b"{}").await?;
        if has_error(&body) {
            return Err(ReadError::InvalidResponse);
        }
        Ok(())
    }

    /// Read both boot banks for uncertain-write recovery.
    ///
    /// # Errors
    ///
    /// Returns a safe read error if the request, response, or deadline fails.
    pub async fn bootbank(&self) -> Result<BootBank, ReadError> {
        let response = timeout_at(
            self.deadline,
            self.client
                .get(format!("{}/cgi.lua/bootbank", self.base))
                .header(COOKIE, self.cookie.clone())
                .send(),
        )
        .await
        .map_err(|_| ReadError::Deadline)?
        .map_err(|_| ReadError::Transport)?;
        let status = response.status();
        let body = timeout_at(self.deadline, bounded(response, MAX_REPLY))
            .await
            .map_err(|_| ReadError::Deadline)??;
        if status != StatusCode::OK {
            return Err(ReadError::InvalidResponse);
        }
        let banks: BootBank =
            serde_json::from_slice(&body).map_err(|_| ReadError::InvalidResponse)?;
        Ok(normalize_banks(banks))
    }

    /// Read the live configuration through this authenticated pinned session.
    ///
    /// # Errors
    ///
    /// Returns a safe read error if the request, response, JSON object, or deadline fails.
    pub async fn read_config(&self) -> Result<Map<String, Value>, ReadError> {
        let response = timeout_at(
            self.deadline,
            self.client
                .get(format!("{}/cgi.lua/config", self.base))
                .header(COOKIE, self.cookie.clone())
                .send(),
        )
        .await
        .map_err(|_| ReadError::Deadline)?
        .map_err(|_| ReadError::Transport)?;
        let status = response.status();
        let body = timeout_at(self.deadline, bounded(response, MAX_REPLY))
            .await
            .map_err(|_| ReadError::Deadline)??;
        if status != StatusCode::OK {
            return Err(ReadError::InvalidResponse);
        }
        let value: Value = serde_json::from_slice(&body).map_err(|_| ReadError::InvalidResponse)?;
        value.as_object().cloned().ok_or(ReadError::InvalidResponse)
    }

    async fn post_json(&self, path: &str, body: &'static [u8]) -> Result<Vec<u8>, ReadError> {
        let response = timeout_at(
            self.deadline,
            self.client
                .post(format!("{}{path}", self.base))
                .header(COOKIE, self.cookie.clone())
                .header(CONTENT_TYPE, "application/json")
                .body(body)
                .send(),
        )
        .await
        .map_err(|_| ReadError::Deadline)?
        .map_err(|_| ReadError::Transport)?;
        let status = response.status();
        let body = timeout_at(self.deadline, bounded(response, MAX_REPLY))
            .await
            .map_err(|_| ReadError::Deadline)??;
        if status != StatusCode::OK {
            return Err(ReadError::InvalidResponse);
        }
        Ok(body)
    }
}

fn normalize_banks(mut banks: BootBank) -> BootBank {
    let active = normalize_firmux(&banks.active.firmux);
    banks.active.firmux = active;
    let backup = normalize_firmux(&banks.backup.firmux);
    banks.backup.firmux = backup;
    banks
}

async fn bounded(response: reqwest::Response, limit: usize) -> Result<Vec<u8>, ReadError> {
    let mut stream = response.bytes_stream();
    let mut body = Vec::new();
    while let Some(part) = stream.next().await {
        let part = part.map_err(|_| ReadError::Transport)?;
        if body.len().saturating_add(part.len()) > limit {
            return Err(ReadError::ResponseTooLarge);
        }
        body.extend_from_slice(&part);
    }
    Ok(body)
}

fn has_error(body: &[u8]) -> bool {
    serde_json::from_slice::<serde_json::Value>(body).is_ok_and(|value| {
        value
            .get("statusCode")
            .and_then(serde_json::Value::as_u64)
            .is_some_and(|status| status >= 400)
            || value
                .get("error")
                .is_some_and(|error| !error.is_null() && error != "")
    })
}

#[cfg(test)]
mod tests {
    use super::{BootBank, has_error, normalize_banks};

    #[test]
    fn bootbank_read_parses_both_firmware_banks() {
        let result = serde_json::from_str::<BootBank>(
            r#"{"active":{"bootbank":1,"firmux":"1.0.0.1"},"backup":{"bootbank":2,"firmux":"1.0.0.2"}}"#,
        );
        assert!(result.is_ok(), "fixture boot banks must be valid");
        if let Ok(banks) = result {
            assert_eq!(banks.active.bootbank, 1);
            assert_eq!(banks.backup.firmux, "1.0.0.2");
        }
    }

    #[test]
    fn bootbank_rev_form_normalizes_both_banks() {
        let banks: BootBank = serde_json::from_str(
            r#"{"active":{"bootbank":1,"firmux":"1.15.2 rev 55273"},"backup":{"bootbank":2,"firmux":"1.15.1 rev 55177"}}"#,
        )
        .unwrap();
        let banks = normalize_banks(banks);
        assert_eq!(banks.active.firmux, "1.15.2.55273");
        assert_eq!(banks.backup.firmux, "1.15.1.55177");
    }

    #[test]
    fn bootbank_dotted_and_malformed_forms_pass_through_safely() {
        let banks: BootBank = serde_json::from_str(
            r#"{"active":{"bootbank":1,"firmux":"1.15.2.55273"},"backup":{"bootbank":2,"firmux":"1.0.0.1"}}"#,
        )
        .unwrap();
        let banks = normalize_banks(banks);
        assert_eq!(banks.active.firmux, "1.15.2.55273");
        assert_eq!(banks.backup.firmux, "1.0.0.1");
        let banks: BootBank = serde_json::from_str(
            r#"{"active":{"bootbank":1,"firmux":"01.15.2 rev 55273"},"backup":{"bootbank":2,"firmux":"unknown"}}"#,
        )
        .unwrap();
        let banks = normalize_banks(banks);
        assert_eq!(banks.active.firmux, "01.15.2 rev 55273");
        assert_eq!(banks.backup.firmux, "unknown");
    }

    #[test]
    fn error_responses_are_rejected_without_exposing_the_body() {
        assert!(has_error(br#"{"error":"upload failed"}"#));
        assert!(has_error(br#"{"statusCode":400}"#));
        assert!(!has_error(b"{}"));
        assert!(!has_error(b"not-json"));
    }
}
