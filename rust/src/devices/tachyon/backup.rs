//! Read a config export after the pinned session verifies device identity.

use serde_json::{Map, Value};
use tokio::time::timeout_at;

use crate::read_contract::{Credential, ReadError, Target};

use super::{read_session, tls};

/// Read an export with an approved pin and a verified serial.
///
/// # Errors
///
/// Returns a safe error code if trust, identity, login, or the export read fails.
pub async fn read_config(
    target: Target<'_>,
    credential: &Credential<'_>,
) -> Result<Map<String, Value>, ReadError> {
    if target.approved_pin.is_none()
        || target
            .expected
            .verified_serial
            .as_deref()
            .is_none_or(str::is_empty)
    {
        return Err(ReadError::IdentityMismatch);
    }
    timeout_at(target.deadline, async {
        let (client, verifier) = tls::client(target.approved_pin)?;
        let base = format!("https://{}", target.address);
        read_session(&client, &base, credential, &verifier, &target, true)
            .await?
            .1
            .ok_or(ReadError::InvalidResponse)
    })
    .await
    .map_err(|_| ReadError::Deadline)?
}
