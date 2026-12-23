use fernet::{Fernet, MultiFernet};
use sqlx::{Sqlite, SqliteConnection, Transaction};
use zeroize::Zeroizing;

use crate::recovery::{SecretStore, StoreError};

pub(crate) mod openbao;
pub(crate) mod password;
pub(crate) mod rotation;

impl SecretStore {
    /// Stage a secret and return its version. Verify the version after device proof.
    ///
    /// # Errors
    ///
    /// Returns an error if recovery is unavailable or SQLite cannot commit the version.
    pub async fn stage_secret(&self, id: &str, value: &[u8]) -> Result<i64, StoreError> {
        let _write = self.writes.lock().await;
        let mut tx = self.database.begin_with("BEGIN IMMEDIATE").await?;
        let version = self.stage_secret_in(&mut tx, id, value).await?;
        tx.commit().await?;
        Ok(version)
    }

    /// Stage a secret in the caller's immediate transaction on the Manager database.
    pub(crate) async fn stage_secret_in(
        &self,
        tx: &mut Transaction<'_, Sqlite>,
        id: &str,
        value: &[u8],
    ) -> Result<i64, StoreError> {
        let (generation, keyring) = self.verified_keyring(tx).await?;
        let version: i64 = sqlx::query_scalar(
            "SELECT COALESCE(MAX(version), 0) + 1 FROM secret_versions WHERE secret_id = ?",
        )
        .bind(id)
        .fetch_one(&mut **tx)
        .await?;
        let payload = secret_payload(id, version, generation, value);
        let ciphertext = keyring.encrypt(&payload);
        sqlx::query("INSERT INTO secret_versions VALUES (?, ?, 'pending', ?, ?)")
            .bind(id)
            .bind(version)
            .bind(generation)
            .bind(ciphertext)
            .execute(&mut **tx)
            .await?;
        Ok(version)
    }

    /// Verify the latest pending version after the caller proves it works.
    ///
    /// # Errors
    ///
    /// Returns an error if the supplied version is stale or the store is unavailable.
    pub async fn verify_secret(&self, id: &str, version: i64) -> Result<(), StoreError> {
        let _write = self.writes.lock().await;
        let mut tx = self.database.begin_with("BEGIN IMMEDIATE").await?;
        self.verify_secret_in(&mut tx, id, version).await?;
        tx.commit().await?;
        Ok(())
    }

    pub(crate) async fn verify_secret_in(
        &self,
        tx: &mut Transaction<'_, Sqlite>,
        id: &str,
        version: i64,
    ) -> Result<(), StoreError> {
        self.verified_keyring(tx).await?;
        let latest: Option<(i64, String)> = sqlx::query_as(
            "SELECT version, state FROM secret_versions WHERE secret_id = ?
             ORDER BY version DESC LIMIT 1",
        )
        .bind(id)
        .fetch_optional(&mut **tx)
        .await?;
        match latest {
            Some((current, state)) if current == version && state == "verified" => return Ok(()),
            Some((current, state)) if current == version && state == "pending" => {}
            _ => return Err(StoreError::Unavailable),
        }
        sqlx::query(
            "UPDATE secret_versions SET state = 'retired'
                     WHERE secret_id = ? AND version < ? AND state != 'retired'",
        )
        .bind(id)
        .bind(version)
        .execute(&mut **tx)
        .await?;
        sqlx::query(
            "UPDATE secret_versions SET state = 'verified'
                     WHERE secret_id = ? AND version = ?",
        )
        .bind(id)
        .bind(version)
        .execute(&mut **tx)
        .await?;
        Ok(())
    }

    /// Read the verified secret for device use. Supply the pending version only for device proof.
    ///
    /// # Errors
    ///
    /// Returns an error if the requested version is unavailable or fails authentication.
    pub async fn secret_for_device(
        &self,
        id: &str,
        pending_version: Option<i64>,
    ) -> Result<Zeroizing<Vec<u8>>, StoreError> {
        self.read_device_secret(id, pending_version, None, false)
            .await
    }

    /// Read the credential for ordinary device work: polls, backups, firmware
    /// dispatch and config pushes. Refuse it while a password rotation is unresolved.
    pub(crate) async fn secret_for_poll(
        &self,
        id: &str,
        version: i64,
        pending: bool,
    ) -> Result<Zeroizing<Vec<u8>>, StoreError> {
        self.read_device_secret(id, pending.then_some(version), Some(version), true)
            .await
    }

    async fn read_device_secret(
        &self,
        id: &str,
        pending_version: Option<i64>,
        exact_version: Option<i64>,
        quarantine: bool,
    ) -> Result<Zeroizing<Vec<u8>>, StoreError> {
        let read_slot = self.slot_readers.read().await;
        let mut tx = self.database.begin().await?;
        let (active_generation, keyring) = self.verified_keyring(&mut tx).await?;
        drop(read_slot);
        let secret = Self::read_secret_in(
            &mut tx,
            id,
            pending_version,
            exact_version,
            quarantine,
            (active_generation, &keyring),
        )
        .await?;
        tx.commit().await?;
        Ok(secret)
    }

    pub(crate) async fn read_secret_in(
        tx: &mut SqliteConnection,
        id: &str,
        pending_version: Option<i64>,
        exact_version: Option<i64>,
        quarantine: bool,
        (active_generation, keyring): (i64, &MultiFernet),
    ) -> Result<Zeroizing<Vec<u8>>, StoreError> {
        let (version, generation, token): (i64, i64, String) = sqlx::query_as(
            "SELECT version, generation, ciphertext FROM secret_versions WHERE secret_id = ?
             AND ((? IS NULL AND state = 'verified') OR (version = ? AND state = 'pending'
                  AND version = (SELECT MAX(version) FROM secret_versions WHERE secret_id = ?)))
             AND (? IS NULL OR version = ?)
             AND NOT (? AND EXISTS (SELECT 1 FROM password_rotations r WHERE r.secret_id = ?
                  AND r.state IN ('staged', 'dispatched', 'recovery_pending')))",
        )
        .bind(id)
        .bind(pending_version)
        .bind(pending_version)
        .bind(id)
        .bind(exact_version)
        .bind(exact_version)
        .bind(quarantine)
        .bind(id)
        .fetch_optional(&mut *tx)
        .await?
        .ok_or(StoreError::Unavailable)?;
        if generation != active_generation {
            return Err(StoreError::Authentication);
        }
        decrypt_secret(keyring, id, version, generation, &token)
    }
}

pub(crate) async fn reencrypt_versions(
    conn: &mut SqliteConnection,
    old_generation: i64,
    old_keyring: &MultiFernet,
    generation: i64,
    new_key: &Fernet,
) -> Result<(), StoreError> {
    let mut cursor = (String::new(), 0_i64);
    loop {
        let rows: Vec<(String, i64, i64, String)> = sqlx::query_as(
            "SELECT secret_id, version, generation, ciphertext FROM secret_versions
             WHERE (secret_id, version) > (?, ?) ORDER BY secret_id, version LIMIT 16",
        )
        .bind(&cursor.0)
        .bind(cursor.1)
        .fetch_all(&mut *conn)
        .await?;
        if rows.is_empty() {
            return Ok(());
        }
        for (id, version, stored_generation, ciphertext) in rows {
            if stored_generation != old_generation {
                return Err(StoreError::Authentication);
            }
            let value = decrypt_secret(old_keyring, &id, version, stored_generation, &ciphertext)?;
            let payload = secret_payload(&id, version, generation, &value);
            sqlx::query(
                "UPDATE secret_versions SET generation = ?, ciphertext = ?
                 WHERE secret_id = ? AND version = ?",
            )
            .bind(generation)
            .bind(new_key.encrypt(&payload))
            .bind(&id)
            .bind(version)
            .execute(&mut *conn)
            .await?;
            cursor = (id, version);
        }
    }
}

fn secret_payload(id: &str, version: i64, generation: i64, value: &[u8]) -> Zeroizing<Vec<u8>> {
    let mut payload = Zeroizing::new(secret_context(id, version, generation).into_bytes());
    payload.extend_from_slice(value);
    payload
}

pub(crate) fn decrypt_secret(
    keyring: &MultiFernet,
    id: &str,
    version: i64,
    generation: i64,
    token: &str,
) -> Result<Zeroizing<Vec<u8>>, StoreError> {
    let data = Zeroizing::new(
        keyring
            .decrypt(token)
            .map_err(|_| StoreError::Authentication)?,
    );
    let value = data
        .strip_prefix(secret_context(id, version, generation).as_bytes())
        .ok_or(StoreError::Authentication)?;
    Ok(Zeroizing::new(value.to_vec()))
}

fn secret_context(id: &str, version: i64, generation: i64) -> String {
    format!("manager.secret.v1:{generation}:{version}:{}:{id}", id.len())
}
