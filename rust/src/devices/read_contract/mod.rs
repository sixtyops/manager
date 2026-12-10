//! Inputs and outcomes for a single read-only device poll.

use std::net::SocketAddr;

use jiff::Timestamp;
use serde::{Deserialize, Serialize};
use thiserror::Error;
use tokio::time::Instant;

pub type Fingerprint = [u8; 32];

#[derive(Clone, Copy, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum Role {
    Ap,
    Cpe,
}

/// The identity checks for a poll. The first poll has no verified serial.
#[derive(Deserialize)]
pub struct ExpectedIdentity {
    pub model: String,
    pub role: Role,
    pub verified_serial: Option<String>,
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

#[derive(Clone, Deserialize, Serialize)]
pub struct AssociatedPeer {
    pub mac: String,
    pub ipv4: Option<String>,
    pub model: Option<String>,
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
