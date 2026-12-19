//! Standalone encrypted seed for password rotation.

use sqlx::{Sqlite, Transaction};
use zeroize::Zeroizing;

use super::{ADMIN_PURPOSE, RotationError};
use crate::{
    recovery::SecretStore,
    secrets::password::{
        DevicePassword, PasswordError, PasswordSource, SourceKey, SourceKind, derive,
    },
};

/// Local seed held encrypted in `SecretStore`. Needs no external service.
pub(super) struct LocalSeed<'a> {
    pub(super) store: &'a SecretStore,
}

impl PasswordSource for LocalSeed<'_> {
    fn key(&self) -> SourceKey<'_> {
        SourceKey {
            kind: SourceKind::Local,
            seed_id: None,
            key_version: 1,
        }
    }

    async fn derive(
        &self,
        seed_id: &str,
        key_version: i64,
        slot: &str,
        purpose: &str,
        version: i64,
    ) -> Result<DevicePassword, PasswordError> {
        // The immutable local seed uses exact secret version 1 as its key version.
        if key_version != 1 {
            return Err(PasswordError::InvalidInput);
        }
        let seed = self
            .store
            .read_device_secret(&seed_secret_id(seed_id), None, Some(key_version), false)
            .await
            .map_err(|_| PasswordError::Unavailable)?;
        derive(&seed, slot, purpose, version)
    }
}

impl SecretStore {
    /// Resolve the standalone seed inside the allocation transaction.
    pub(super) async fn seed_id_in(
        &self,
        tx: &mut Transaction<'_, Sqlite>,
    ) -> Result<String, RotationError> {
        if let Some(seed_id) =
            sqlx::query_scalar("SELECT seed_id FROM password_kdf_seeds WHERE purpose = ?")
                .bind(ADMIN_PURPOSE)
                .fetch_optional(&mut **tx)
                .await?
        {
            return Ok(seed_id);
        }
        let seed_id = format!(
            "local-{}",
            crate::auth::request_id().map_err(|_| PasswordError::Random)?
        );
        let seed = new_seed()?;
        let secret_id = seed_secret_id(&seed_id);
        let version = self.stage_secret_in(tx, &secret_id, &seed).await?;
        self.verify_secret_in(tx, &secret_id, version).await?;
        sqlx::query("INSERT INTO password_kdf_seeds (purpose, seed_id) VALUES (?, ?)")
            .bind(ADMIN_PURPOSE)
            .bind(&seed_id)
            .execute(&mut **tx)
            .await?;
        Ok(seed_id)
    }
}

fn seed_secret_id(seed_id: &str) -> String {
    format!("kdf-seed:{seed_id}")
}

/// New local seed: 32 OS-CSPRNG bytes as 64 lowercase hex characters. The HMAC
/// key is the UTF-8 text, as in `secret_kdf.derive(seed: str, ...)`.
fn new_seed() -> Result<Zeroizing<Vec<u8>>, PasswordError> {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut bytes = Zeroizing::new([0_u8; 32]);
    getrandom::fill(bytes.as_mut_slice()).map_err(|_| PasswordError::Random)?;
    let mut seed = Zeroizing::new(Vec::with_capacity(64));
    for byte in bytes.iter() {
        seed.push(HEX[usize::from(byte >> 4)]);
        seed.push(HEX[usize::from(byte & 0x0f)]);
    }
    Ok(seed)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn new_seeds_are_256_bit_hex_and_distinct() {
        let first = new_seed().unwrap();
        let second = new_seed().unwrap();
        assert_eq!(first.len(), 64);
        assert!(
            first
                .iter()
                .all(|byte| byte.is_ascii_hexdigit() && !byte.is_ascii_uppercase())
        );
        assert_ne!(*first, *second);
    }
}
