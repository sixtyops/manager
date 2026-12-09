use fernet::{Fernet, MultiFernet};
use sqlx::{Sqlite, SqliteConnection, Transaction};
use zeroize::Zeroizing;

use crate::{
    auth::Admin,
    recovery::{SecretStore, StoreError},
};

impl SecretStore {
    /// Stage a secret and return its version. Verify the version after device proof.
    ///
    /// # Errors
    ///
    /// Returns an error if recovery is unavailable or SQLite cannot commit the version.
    pub async fn stage_secret(&self, id: &str, value: &[u8]) -> Result<i64, StoreError> {
        self.stage_version(id, value, None, None).await
    }

    pub(crate) async fn stage_secret_for_admin(
        &self,
        id: &str,
        value: &[u8],
        operation_id: Option<i64>,
        admin: &Admin,
    ) -> Result<i64, StoreError> {
        let operation = match operation_id {
            Some(id) if id <= 0 => return Err(StoreError::InvalidOperation),
            Some(id) => Some((admin.actor(), id)),
            None => None,
        };
        self.stage_version(id, value, operation, Some(admin)).await
    }

    async fn stage_version(
        &self,
        id: &str,
        value: &[u8],
        operation: Option<(&str, i64)>,
        admin: Option<&Admin>,
    ) -> Result<i64, StoreError> {
        let _write = self.writes.lock().await;
        let mut tx = self.database.begin_with("BEGIN IMMEDIATE").await?;
        let (generation, keyring) = self.verified_keyring(&mut tx).await?;
        if let Some((actor, operation_id)) = operation
            && let Some(version) = sqlx::query_scalar(
                "SELECT version FROM secret_write_results
                 WHERE actor = ? AND secret_id = ? AND operation_id = ?",
            )
            .bind(actor)
            .bind(id)
            .bind(operation_id)
            .fetch_optional(&mut *tx)
            .await?
        {
            return Ok(version);
        }
        let version = insert_pending_version(&mut tx, id, value, generation, &keyring).await?;
        if let Some((actor, operation_id)) = operation {
            sqlx::query("INSERT INTO secret_write_results VALUES (?, ?, ?, ?)")
                .bind(actor)
                .bind(id)
                .bind(operation_id)
                .bind(version)
                .execute(&mut *tx)
                .await?;
        }
        if let Some(admin) = admin
            && version > 1
        {
            admin
                .record_target(
                    &mut tx,
                    "secret.rotation_staged",
                    &format!("{id}:{version}"),
                )
                .await?;
        }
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
        insert_pending_version(tx, id, value, generation, &keyring).await
    }

    /// Verify the latest pending version after the caller proves it works.
    ///
    /// # Errors
    ///
    /// Returns an error if the supplied version is stale or the store is unavailable.
    pub async fn verify_secret(&self, id: &str, version: i64) -> Result<(), StoreError> {
        let _write = self.writes.lock().await;
        let mut tx = self.database.begin_with("BEGIN IMMEDIATE").await?;
        self.verified_keyring(&mut tx).await?;
        let latest: Option<(i64, String)> = sqlx::query_as(
            "SELECT version, state FROM secret_versions WHERE secret_id = ?
             ORDER BY version DESC LIMIT 1",
        )
        .bind(id)
        .fetch_optional(&mut *tx)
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
        .execute(&mut *tx)
        .await?;
        sqlx::query(
            "UPDATE secret_versions SET state = 'verified'
                     WHERE secret_id = ? AND version = ?",
        )
        .bind(id)
        .bind(version)
        .execute(&mut *tx)
        .await?;
        tx.commit().await?;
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
        let readers = self.key_slot_readers.read().await;
        let mut tx = self.database.begin().await?;
        let (active_generation, keyring) = self.verified_keyring(&mut tx).await?;
        drop(readers);
        let (version, generation, token): (i64, i64, String) = sqlx::query_as(
            "SELECT version, generation, ciphertext FROM secret_versions WHERE secret_id = ?
             AND ((? IS NULL AND state = 'verified') OR (version = ? AND state = 'pending'
                  AND version = (SELECT MAX(version) FROM secret_versions WHERE secret_id = ?)))",
        )
        .bind(id)
        .bind(pending_version)
        .bind(pending_version)
        .bind(id)
        .fetch_optional(&mut *tx)
        .await?
        .ok_or(StoreError::Unavailable)?;
        tx.commit().await?;
        if generation != active_generation {
            return Err(StoreError::Authentication);
        }
        decrypt_secret(&keyring, id, version, generation, &token)
    }
}

async fn insert_pending_version(
    conn: &mut SqliteConnection,
    id: &str,
    value: &[u8],
    generation: i64,
    keyring: &MultiFernet,
) -> Result<i64, StoreError> {
    let version: i64 = sqlx::query_scalar(
        "SELECT COALESCE(MAX(version), 0) + 1 FROM secret_versions WHERE secret_id = ?",
    )
    .bind(id)
    .fetch_one(&mut *conn)
    .await?;
    let payload = secret_payload(id, version, generation, value);
    let ciphertext = keyring.encrypt(&payload);
    sqlx::query("INSERT INTO secret_versions VALUES (?, ?, 'pending', ?, ?)")
        .bind(id)
        .bind(version)
        .bind(generation)
        .bind(ciphertext)
        .execute(conn)
        .await?;
    Ok(version)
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

fn decrypt_secret(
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
