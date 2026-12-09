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

/// The device facts that a poll must confirm.
#[derive(Deserialize, Serialize)]
pub struct Identity {
    pub model: String,
    pub serial: String,
    pub role: Role,
    pub firmware: String,
}

pub struct Target<'a> {
    pub address: SocketAddr,
    pub approved_pin: Option<Fingerprint>,
    pub expected: &'a Identity,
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
