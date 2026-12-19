//! Pinned HTTPS firmware operations for Tachyon devices.

use std::{collections::BTreeMap, path::Path};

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

use crate::read_contract::{
    Credential, ExpectedIdentity, Fingerprint, PortSample, ReadError, Target,
};

use super::{normalize_firmux, read_session, tls};

const MAX_REPLY: usize = 256 * 1024;

/// Authenticated pinned session used for one Tachyon firmware attempt.
pub struct Session {
    client: Client,
    base: String,
    cookie: HeaderValue,
    deadline: Instant,
    pub(crate) uptime: Option<f64>,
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
            let (client, verifier) = tls::firmware_client(Some(pin))?;
            let base = format!("https://{address}");
            let target = Target {
                address,
                approved_pin: Some(pin),
                expected,
                deadline,
            };
            let (identity, _, cookie, uptime) =
                read_session(&client, &base, credential, &verifier, &target, false).await?;
            Ok((
                Self {
                    client,
                    base,
                    cookie,
                    deadline,
                    uptime,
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

    /// Flash the staged image and trigger the radio to reboot.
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

    /// Read both boot banks for uncertain-write recovery.
    ///
    /// # Errors
    ///
    /// Returns a safe read error if the request, response, or deadline fails.
    pub async fn bootbank(&self) -> Result<BootBank, ReadError> {
        let body = self.get("/cgi.lua/bootbank").await?;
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
        let body = self.get("/cgi.lua/config").await?;
        let value: Value = serde_json::from_slice(&body).map_err(|_| ReadError::InvalidResponse)?;
        value.as_object().cloned().ok_or(ReadError::InvalidResponse)
    }

    /// Read the link state and byte counters of every physical switch port.
    ///
    /// # Errors
    ///
    /// Returns a safe read error if a request or the deadline fails, or if
    /// any physical port lacks a link state or wired byte counters.
    pub async fn port_telemetry(&self) -> Result<BTreeMap<String, PortSample>, ReadError> {
        let ethernet = self.get("/cgi.lua/status?type=ethernet").await?;
        let interfaces = self.get("/cgi.lua/status?type=interfaces").await?;
        parse_port_telemetry(&ethernet, &interfaces)
    }

    async fn get(&self, path: &str) -> Result<Vec<u8>, ReadError> {
        let response = timeout_at(
            self.deadline,
            self.client
                .get(format!("{}{path}", self.base))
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
        Ok(body)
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

#[derive(Deserialize)]
struct EthernetStatus {
    ethernet: Ethernet,
}

#[derive(Deserialize)]
struct Ethernet {
    ports: BTreeMap<String, EthernetPort>,
}

#[derive(Deserialize)]
struct EthernetPort {
    link: bool,
}

#[derive(Deserialize)]
struct InterfaceStatus {
    interfaces: BTreeMap<String, Interface>,
}

#[derive(Deserialize)]
struct Interface {
    #[serde(rename = "type")]
    kind: Option<String>,
    rx_bytes: Option<u64>,
    tx_bytes: Option<u64>,
}

/// Join `status?type=ethernet` link states with the `status?type=interfaces`
/// counters of the same wired port. Bridges, VLANs and loopback are not
/// physical ports and are ignored. An empty port list, a port without a
/// link state, or a port without wired byte counters fails closed.
pub(crate) fn parse_port_telemetry(
    ethernet: &[u8],
    interfaces: &[u8],
) -> Result<BTreeMap<String, PortSample>, ReadError> {
    let ethernet: EthernetStatus =
        serde_json::from_slice(ethernet).map_err(|_| ReadError::InvalidResponse)?;
    let mut interfaces: InterfaceStatus =
        serde_json::from_slice(interfaces).map_err(|_| ReadError::InvalidResponse)?;
    if ethernet.ethernet.ports.is_empty() {
        return Err(ReadError::InvalidResponse);
    }
    ethernet
        .ethernet
        .ports
        .into_iter()
        .map(|(name, port)| {
            let counters = interfaces
                .interfaces
                .remove(&name)
                .filter(|interface| interface.kind.as_deref() == Some("wired"));
            let (Some(rx_bytes), Some(tx_bytes)) = counters.map_or((None, None), |interface| {
                (interface.rx_bytes, interface.tx_bytes)
            }) else {
                return Err(ReadError::InvalidResponse);
            };
            Ok((
                name,
                PortSample {
                    link: port.link,
                    rx_bytes,
                    tx_bytes,
                },
            ))
        })
        .collect()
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
    use super::{BootBank, has_error, normalize_banks, parse_port_telemetry};
    use crate::read_contract::{PortSample, ReadError};

    const ETHERNET: &[u8] =
        include_bytes!("../../../../tests/fixtures/tachyon/switch_ethernet.json");
    const SAMPLE1: &[u8] =
        include_bytes!("../../../../tests/fixtures/tachyon/switch_interfaces_sample1.json");
    const SAMPLE2: &[u8] =
        include_bytes!("../../../../tests/fixtures/tachyon/switch_interfaces_sample2.json");

    #[test]
    fn live_capture_parses_six_physical_ports_without_bridges() {
        let ports = parse_port_telemetry(ETHERNET, SAMPLE1).unwrap();
        assert_eq!(
            ports.keys().map(String::as_str).collect::<Vec<_>>(),
            ["eth0", "eth1", "eth2", "eth3", "eth4", "eth5"]
        );
        let up: Vec<_> = ports
            .iter()
            .filter(|(_, port)| port.link)
            .map(|(name, _)| name.as_str())
            .collect();
        assert_eq!(up, ["eth0", "eth1", "eth2", "eth3"]);
        assert_eq!(
            ports["eth0"],
            PortSample {
                link: true,
                rx_bytes: 2_569_473_050,
                tx_bytes: 3_917_714_609,
            }
        );
    }

    #[test]
    fn live_samples_show_bidirectional_traffic_only_on_linked_ports() {
        let first = parse_port_telemetry(ETHERNET, SAMPLE1).unwrap();
        let second = parse_port_telemetry(ETHERNET, SAMPLE2).unwrap();
        for (name, port) in &first {
            let later = second[name];
            let both = later.rx_bytes > port.rx_bytes && later.tx_bytes > port.tx_bytes;
            assert_eq!(both, port.link, "{name}");
        }
    }

    #[test]
    fn missing_or_malformed_port_telemetry_fails_closed() {
        let ethernet = |body: &str| format!(r#"{{"ethernet":{{"ports":{body}}}}}"#);
        let wired = r#"{"interfaces":{"eth0":{"type":"wired","rx_bytes":1,"tx_bytes":2}}}"#;
        for (ethernet, interfaces) in [
            (ethernet("{}"), wired.to_owned()),
            (ethernet(r#"{"eth0":{"name":"eth0"}}"#), wired.to_owned()),
            (ethernet(r#"{"eth0":{"link":"up"}}"#), wired.to_owned()),
            (
                ethernet(r#"{"eth0":{"link":true}}"#),
                r#"{"interfaces":{}}"#.to_owned(),
            ),
            (
                ethernet(r#"{"eth0":{"link":true}}"#),
                r#"{"interfaces":{"eth0":{"rx_bytes":1,"tx_bytes":2}}}"#.to_owned(),
            ),
            (
                ethernet(r#"{"eth0":{"link":true}}"#),
                r#"{"interfaces":{"eth0":{"type":"wired","rx_bytes":1}}}"#.to_owned(),
            ),
            (
                ethernet(r#"{"eth0":{"link":true}}"#),
                r#"{"interfaces":{"eth0":{"type":"wired","rx_bytes":-1,"tx_bytes":2}}}"#.to_owned(),
            ),
            ("[]".to_owned(), wired.to_owned()),
            (ethernet(r#"{"eth0":{"link":true}}"#), "not-json".to_owned()),
        ] {
            assert!(
                matches!(
                    parse_port_telemetry(ethernet.as_bytes(), interfaces.as_bytes()),
                    Err(ReadError::InvalidResponse)
                ),
                "{ethernet} {interfaces}"
            );
        }
        assert!(
            parse_port_telemetry(
                ethernet(r#"{"eth0":{"link":false}}"#).as_bytes(),
                wired.as_bytes()
            )
            .is_ok()
        );
    }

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
