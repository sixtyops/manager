use std::sync::Arc;

use argon2::{
    Argon2, PasswordHash, PasswordHasher, PasswordVerifier,
    password_hash::{Error, SaltString},
};
use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
use sha2::{Digest, Sha256};
use tokio::{sync::OwnedSemaphorePermit, task};

use super::{AuthError, AuthService};

pub(super) const MAX_BYTES: usize = 1024;

impl AuthService {
    pub(super) fn hash_slot(&self) -> Result<OwnedSemaphorePermit, AuthError> {
        Arc::clone(&self.hash_slots)
            .try_acquire_owned()
            .map_err(|_| AuthError::Limited(1))
    }
}

pub(super) async fn hash(
    password: String,
    permit: OwnedSemaphorePermit,
) -> Result<String, AuthError> {
    task::spawn_blocking(move || {
        let _permit = permit;
        let mut entropy = [0; 16];
        getrandom::fill(&mut entropy).map_err(|_| AuthError::Crypto)?;
        let salt = SaltString::encode_b64(&entropy).map_err(|_| AuthError::Crypto)?;
        Argon2::default()
            .hash_password(password.as_bytes(), &salt)
            .map(|hash| hash.to_string())
            .map_err(|_| AuthError::Crypto)
    })
    .await
    .map_err(|_| AuthError::Crypto)?
}

pub(super) async fn verify(
    password: String,
    stored: Option<String>,
    permit: OwnedSemaphorePermit,
) -> Result<bool, AuthError> {
    task::spawn_blocking(move || {
        let _permit = permit;
        let argon = Argon2::default();
        let Some(stored) = stored else {
            let mut unused = [0; 32];
            argon
                .hash_password_into(password.as_bytes(), b"unknown-account", &mut unused)
                .map_err(|_| AuthError::Crypto)?;
            return Ok(false);
        };
        let hash = PasswordHash::new(&stored).map_err(|_| AuthError::Crypto)?;
        match argon.verify_password(password.as_bytes(), &hash) {
            Ok(()) => Ok(true),
            Err(Error::Password) => Ok(false),
            Err(_) => Err(AuthError::Crypto),
        }
    })
    .await
    .map_err(|_| AuthError::Crypto)?
}

pub(super) fn random_id() -> Result<String, AuthError> {
    let mut bytes = [0; 32];
    getrandom::fill(&mut bytes).map_err(|_| AuthError::Crypto)?;
    Ok(URL_SAFE_NO_PAD.encode(bytes))
}

pub(super) fn digest(token: &str) -> [u8; 32] {
    Sha256::digest(token.as_bytes()).into()
}
