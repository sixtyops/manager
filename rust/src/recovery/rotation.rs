use fernet::Fernet;
use serde::Serialize;
use sqlx::SqliteConnection;
use zeroize::Zeroizing;

use crate::auth::Admin;

use super::{
    Keyring, RecoveryRow, SecretStore, StoreError, files, prune_files, recovery_row,
    unwrap_keyring, wrap_keyring,
};

#[derive(Serialize)]
pub(super) struct Rotation {
    status: &'static str,
    operation_id: i64,
    pub(super) generation: i64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) recovery_key: Option<Zeroizing<String>>,
}

impl Rotation {
    fn complete(
        operation_id: i64,
        generation: i64,
        recovery_key: Option<Zeroizing<String>>,
    ) -> Self {
        Self {
            status: "complete",
            operation_id,
            generation,
            recovery_key,
        }
    }
}

impl SecretStore {
    pub(super) async fn current_rotation_id(
        &self,
        admin: &Admin,
    ) -> Result<Option<i64>, StoreError> {
        Ok(sqlx::query_scalar(
            "SELECT operation_id FROM recovery_rotations JOIN recovery_keyring USING (generation)
             WHERE actor = ?",
        )
        .bind(admin.actor())
        .fetch_optional(&self.database)
        .await?)
    }

    pub(super) async fn rotate_recovery(
        &self,
        operation_id: i64,
        admin: &Admin,
    ) -> Result<Rotation, StoreError> {
        if operation_id <= 0 {
            return Err(StoreError::InvalidOperation);
        }
        let _write = self.writes.lock().await;
        let mut tx = self.database.begin_with("BEGIN IMMEDIATE").await?;
        let row = recovery_row(&mut tx)
            .await?
            .filter(|row| row.verified)
            .ok_or(StoreError::Unverified)?;
        let committed: Option<i64> = sqlx::query_scalar(
            "SELECT generation FROM recovery_rotations WHERE actor = ? AND operation_id = ?",
        )
        .bind(admin.actor())
        .bind(operation_id)
        .fetch_optional(&mut *tx)
        .await?;
        if let Some(generation) = committed {
            let key = if generation == row.generation {
                let key = files::read_slot(&self.key_dir, &row.key_slot).await?;
                unwrap_keyring(&row, &key)?;
                Some(key)
            } else {
                None
            };
            return Ok(Rotation::complete(operation_id, generation, key));
        }

        let result = self
            .prepare_rotation(&mut tx, &row, operation_id, admin)
            .await?;
        tx.commit().await?;

        // A reader can still be loading the key for its pre-commit SQLite snapshot.
        let _readers = self.key_slot_readers.write().await;
        if prune_files(self.key_dir.clone(), None, move |name| name == row.key_slot)
            .await
            .is_err()
        {
            tracing::warn!("Manager could not remove the previous recovery key slot.");
        }
        Ok(result)
    }

    async fn prepare_rotation(
        &self,
        conn: &mut SqliteConnection,
        row: &RecoveryRow,
        operation_id: i64,
        admin: &Admin,
    ) -> Result<Rotation, StoreError> {
        let previous = self.service_keyring(row).await?;
        let generation = row
            .generation
            .checked_add(1)
            .ok_or(StoreError::Unavailable)?;
        let recovery_key = Zeroizing::new(Fernet::generate_key());
        let data_key = Zeroizing::new(Fernet::generate_key());
        let next = Fernet::new(&data_key).ok_or(StoreError::Authentication)?;
        let wrapped = wrap_keyring(
            &recovery_key,
            &Keyring {
                generation,
                keys: vec![data_key],
            },
        )?;

        crate::secrets::reencrypt_versions(conn, row.generation, &previous, generation, &next)
            .await?;
        sqlx::query(
            "INSERT INTO recovery_rotations (actor, operation_id, generation) VALUES (?, ?, ?)",
        )
        .bind(admin.actor())
        .bind(operation_id)
        .bind(generation)
        .execute(&mut *conn)
        .await?;
        admin
            .record(conn, "recovery.rotation_completed", generation)
            .await?;
        let slot = files::write_slot(self.key_dir.clone(), recovery_key.clone()).await?;
        sqlx::query(
            "UPDATE recovery_keyring SET key_slot = ?, generation = ?, wrapped_keyring = ?
             WHERE singleton = 1",
        )
        .bind(slot)
        .bind(generation)
        .bind(wrapped)
        .execute(&mut *conn)
        .await?;
        Ok(Rotation::complete(
            operation_id,
            generation,
            Some(recovery_key),
        ))
    }
}

#[cfg(test)]
mod tests;
