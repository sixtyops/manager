//! Inputs and outcomes for a single read-only device poll.

use std::net::{IpAddr, SocketAddr};

use jiff::Timestamp;
use serde::{Deserialize, Serialize};
use thiserror::Error;
use tokio::time::Instant;

pub(crate) mod tls;

pub type Fingerprint = [u8; 32];

pub(crate) const MAX_PEERS: usize = 512;

pub(crate) fn management_address(address: IpAddr) -> bool {
    let IpAddr::V4(ip) = address.to_canonical() else {
        return false;
    };
    let [first, second, _, _] = ip.octets();
    ip.is_private() || (first == 100 && (64..=127).contains(&second))
}

#[derive(Clone, Copy, Debug, Deserialize, Serialize, PartialEq, Eq, sqlx::Type)]
#[serde(rename_all = "lowercase")]
#[sqlx(rename_all = "lowercase")]
pub enum Role {
    Ap,
    Cpe,
    Router,
    Switch,
}

impl Role {
    /// Every role, in storage order.
    pub const ALL: [Self; 4] = [Self::Ap, Self::Cpe, Self::Router, Self::Switch];

    /// The lowercase value stored in `devices.role`.
    #[must_use]
    pub const fn key(self) -> &'static str {
        match self {
            Self::Ap => "ap",
            Self::Cpe => "cpe",
            Self::Router => "router",
            Self::Switch => "switch",
        }
    }
}

/// The identity checks for a poll. The first poll has no verified serial.
#[derive(Deserialize)]
pub struct ExpectedIdentity {
    pub model: String,
    pub role: Role,
    pub verified_serial: Option<String>,
}

/// Vendor identity discovered by probing a pending-discovery device.
/// Carried with a verified read so inventory can replace the placeholder
/// `unknown` vendor, model, and role exactly once.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DiscoveredIdentity {
    pub vendor: String,
    pub model: String,
    pub role: Role,
}

/// The device facts observed in a verified poll.
#[derive(Serialize)]
pub struct Identity {
    pub model: String,
    pub serial: String,
    pub role: Role,
    pub firmware: String,
    #[serde(skip_serializing)]
    pub interface_macs: Vec<String>,
    #[serde(skip_serializing)]
    pub peers: Option<Vec<AssociatedPeer>>,
}

/// One physical port read for post-update switch and router health checks.
/// Byte counters are cumulative since the device booted.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PortSample {
    pub link: bool,
    pub rx_bytes: u64,
    pub tx_bytes: u64,
}

#[derive(Clone, Deserialize, Serialize)]
pub struct AssociatedPeer {
    pub mac: String,
    pub ipv4: Option<String>,
    pub model: Option<String>,
    pub firmware: Option<String>,
    pub system_name: Option<String>,
}

/// AP-reported text is for display only. Drop invalid fields independently.
pub(crate) fn peer_text(raw: &str) -> Option<&str> {
    let text = raw.trim();
    (!text.is_empty()
        && text.chars().take(256).count() <= 255
        && !text.chars().any(char::is_control))
    .then_some(text)
}

pub struct Target<'a> {
    pub address: SocketAddr,
    pub approved_pin: Option<Fingerprint>,
    pub expected: &'a ExpectedIdentity,
    pub deadline: Instant,
}

#[derive(Serialize)]
pub struct Credential<'a> {
    pub username: &'a str,
    pub password: &'a str,
}

pub enum ReadOutcome {
    /// Certificate presented during discovery. An admin must verify it before use.
    TrustPending(Fingerprint),
    Verified {
        identity: Identity,
        observed_at: Timestamp,
    },
}

#[derive(Debug, Error)]
pub enum ReadError {
    #[error("deadline")]
    Deadline,
    #[error("transport")]
    Transport,
    #[error("https_disabled")]
    HttpsDisabled,
    #[error("invalid_tls")]
    Tls,
    #[error("certificate_changed")]
    CertificateChanged,
    #[error("redirect")]
    Redirect,
    #[error("authentication_failed")]
    Authentication,
    #[error("session_expired")]
    SessionExpired,
    #[error("invalid_response")]
    InvalidResponse,
    #[error("response_too_large")]
    ResponseTooLarge,
    #[error("identity_mismatch")]
    IdentityMismatch,
}
