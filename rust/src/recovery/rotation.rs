use fernet::Fernet;
use serde::Serialize;
use zeroize::Zeroizing;

use crate::auth::Admin;

use super::{Keyring, SecretStore, StoreError, files, recovery_row, unwrap_keyring, wrap_keyring};

#[derive(Serialize)]
pub(super) struct Rotation {
    status: &'static str,
    operation_id: i64,
    generation: i64,
}

impl SecretStore {
    pub(super) async fn current_rotation_id(&self) -> Result<Option<i64>, StoreError> {
        Ok(sqlx::query_scalar(
            "SELECT operation_id FROM recovery_rotations JOIN recovery_keyring USING (generation)",
        )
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
        let committed: Option<i64> =
            sqlx::query_scalar("SELECT generation FROM recovery_rotations WHERE operation_id = ?")
                .bind(operation_id)
                .fetch_optional(&mut *tx)
                .await?;
        let generation = if let Some(generation) = committed {
            generation
        } else {
            let generation = self.rewrite_generation(&mut tx, &row).await?;
            sqlx::query("INSERT INTO recovery_rotations (operation_id, generation) VALUES (?, ?)")
                .bind(operation_id)
                .bind(generation)
                .execute(&mut *tx)
                .await?;
            admin
                .record(&mut tx, "recovery.rotation_completed", generation)
                .await?;

            #[cfg(test)]
            if let Some(pause) = &self.rotation_pause {
                pause.wait().await;
                pause.wait().await;
            }

            generation
        };
        tx.commit().await?;
        Ok(Rotation {
            status: "complete",
            operation_id,
            generation,
        })
    }

    async fn rewrite_generation(
        &self,
        conn: &mut sqlx::SqliteConnection,
        row: &super::RecoveryRow,
    ) -> Result<i64, StoreError> {
        let recovery_key = files::read_slot(&self.key_dir, &row.key_slot).await?;
        let previous = unwrap_keyring(row, &recovery_key)?;
        let generation = row
            .generation
            .checked_add(1)
            .ok_or(StoreError::Unavailable)?;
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
        crate::snapshots::rotate(conn, row.generation, &previous, generation, &next).await?;
        sqlx::query(
            "UPDATE recovery_keyring SET generation = ?, wrapped_keyring = ? WHERE singleton = 1",
        )
        .bind(generation)
        .bind(wrapped)
        .execute(conn)
        .await?;
        Ok(generation)
    }
}

#[cfg(test)]
mod tests;
