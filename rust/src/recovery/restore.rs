use std::{path::Path, sync::Arc};

use serde::Serialize;
use sqlx::{Connection, SqliteConnection};
use tempfile::TempPath;
use thiserror::Error;
use url::Url;
use zeroize::Zeroizing;

use crate::{
    auth::{Admin, AuthError},
    secrets::decrypt_secret,
};

use super::{RecoveryRow, SecretStore, StoreError, files, recovery_row, unwrap_keyring};

const INVENTORY_MIGRATION: &str = include_str!("../../migrations/0005_inventory.sql");

pub(super) const UPLOAD_PREFIX: &str = ".restore-";
pub(super) type StagedUpload = Option<(i64, Arc<TempPath>)>;

#[derive(Debug, Error)]
pub(super) enum RestoreError {
    #[error("Supply this installation's recovery key.")]
    MissingKey,
    #[error("Check the recovery key and backup integrity.")]
    InvalidBackup,
    #[error("Use a new operation ID for a different backup.")]
    OperationConflict,
    #[error(transparent)]
    Auth(#[from] AuthError),
    #[error(transparent)]
    Store(#[from] StoreError),
}

impl From<sqlx::Error> for RestoreError {
    fn from(error: sqlx::Error) -> Self {
        Self::Store(error.into())
    }
}

#[derive(sqlx::FromRow, Serialize)]
pub(super) struct Restored {
    operation_id: i64,
    backup_id: i64,
    generation: i64,
}

impl SecretStore {
    pub(super) async fn last_restore(&self) -> Result<Option<Restored>, StoreError> {
        Ok(sqlx::query_as(
            "SELECT operation_id, backup_id, generation FROM recovery_restores
             ORDER BY id DESC LIMIT 1",
        )
        .fetch_optional(&self.database)
        .await?)
    }

    pub(super) async fn restore(
        &self,
        backup_id: i64,
        operation_id: i64,
        key: Option<Zeroizing<String>>,
        admin: &Admin,
    ) -> Result<Restored, RestoreError> {
        if backup_id <= 0 || operation_id <= 0 {
            return Err(StoreError::InvalidOperation.into());
        }
        let _write = self.writes.lock().await;
        let result = match key.filter(|key| !key.is_empty()) {
            Some(key) => {
                self.restore_backup(backup_id, operation_id, key, admin)
                    .await
            }
            None => Err(RestoreError::MissingKey),
        };
        if matches!(
            result,
            Err(RestoreError::MissingKey | RestoreError::InvalidBackup)
        ) {
            let mut conn = self.database.acquire().await?;
            admin
                .record(&mut conn, "recovery.restore_rejected", backup_id)
                .await?;
        }
        result
    }

    async fn restore_backup(
        &self,
        backup_id: i64,
        operation_id: i64,
        key: Zeroizing<String>,
        admin: &Admin,
    ) -> Result<Restored, RestoreError> {
        let mut conn = self.database.acquire().await?;
        admin.require_current(&mut conn).await?;
        if let Some(result) = sqlx::query_as::<_, Restored>(
            "SELECT operation_id, backup_id, generation FROM recovery_restores
             WHERE operation_id = ?",
        )
        .bind(operation_id)
        .fetch_optional(&mut *conn)
        .await?
        {
            if result.backup_id != backup_id {
                return Err(RestoreError::OperationConflict);
            }
            let row = recovery_row(&mut conn)
                .await?
                .ok_or(RestoreError::InvalidBackup)?;
            unwrap_keyring(&row, &key).map_err(|_| RestoreError::InvalidBackup)?;
            return Ok(result);
        }

        let upload = self
            .upload
            .lock()
            .await
            .as_ref()
            .filter(|(id, _)| *id == backup_id)
            .map(|(_, path)| Arc::clone(path));
        let export;
        let path: &Path = if let Some(path) = &upload {
            path.as_ref().as_ref()
        } else {
            export = self.export_path(backup_id).await?;
            &export
        };
        // Discard the connection with its read-only attachment and schema settings.
        conn.close_on_drop();
        let (row, inventory, standards) = validate(&mut conn, path, &key)
            .await
            .map_err(|_| RestoreError::InvalidBackup)?;

        let mut tx = conn.begin_with("BEGIN IMMEDIATE").await?;
        admin.require_current(&mut tx).await?;
        replace_rows(&mut tx, inventory, standards).await?;
        sqlx::query(
            "INSERT INTO recovery_restores (operation_id, backup_id, generation) VALUES (?, ?, ?)",
        )
        .bind(operation_id)
        .bind(backup_id)
        .bind(row.generation)
        .execute(&mut *tx)
        .await?;
        admin
            .record(&mut tx, "recovery.restore_completed", backup_id)
            .await?;
        let slot = files::write_slot(self.key_dir.clone(), key).await?;
        sqlx::query("INSERT OR REPLACE INTO recovery_keyring VALUES (1, 1, ?, ?, ?, 1)")
            .bind(slot)
            .bind(row.generation)
            .bind(row.wrapped_keyring)
            .execute(&mut *tx)
            .await?;
        tx.commit().await?;

        Ok(Restored {
            operation_id,
            backup_id,
            generation: row.generation,
        })
    }
}

async fn validate(
    conn: &mut SqliteConnection,
    path: &Path,
    key: &str,
) -> Result<(RecoveryRow, bool, bool), RestoreError> {
    let mut uri = Url::from_file_path(path).map_err(|()| RestoreError::InvalidBackup)?;
    uri.set_query(Some("mode=ro&immutable=1"));
    sqlx::query("PRAGMA trusted_schema = OFF")
        .execute(&mut *conn)
        .await?;
    sqlx::query("ATTACH DATABASE ? AS backup")
        .bind(uri.as_str())
        .execute(&mut *conn)
        .await?;
    let original_devices = INVENTORY_MIGRATION
        .split(';')
        .map(str::trim)
        .find(|sql| sql.starts_with("CREATE TABLE devices "))
        .ok_or(RestoreError::InvalidBackup)?;
    let unknown_schema: bool = sqlx::query_scalar(
        "WITH supported_schema AS (
             SELECT type, name, tbl_name, sql FROM main.sqlite_schema
             UNION ALL SELECT 'table', 'devices', 'devices', ?
         )
         SELECT EXISTS (
             SELECT type, name, tbl_name, sql FROM backup.sqlite_schema
             EXCEPT SELECT * FROM supported_schema
         )",
    )
    .bind(original_devices)
    .fetch_one(&mut *conn)
    .await?;
    if unknown_schema {
        return Err(RestoreError::InvalidBackup);
    }
    let integrity: String = sqlx::query_scalar("PRAGMA backup.integrity_check(1)")
        .fetch_one(&mut *conn)
        .await?;
    if integrity != "ok"
        || sqlx::query("PRAGMA backup.foreign_key_check")
            .fetch_optional(&mut *conn)
            .await?
            .is_some()
    {
        return Err(RestoreError::InvalidBackup);
    }

    let (compatible, inventory, standards): (bool, bool, bool) = sqlx::query_as(
        "SELECT
            NOT EXISTS (
                SELECT version, checksum FROM backup._sqlx_migrations WHERE success
                EXCEPT SELECT version, checksum FROM main._sqlx_migrations WHERE success
            )
            AND (SELECT count(*) FROM backup._sqlx_migrations WHERE success AND version BETWEEN 1 AND 4) = 4
            AND (SELECT count(*) FROM backup.sqlite_schema WHERE name IN ('sites', 'devices')) IN (0, 2),
            EXISTS (SELECT 1 FROM backup.sqlite_schema WHERE name = 'devices'),
            EXISTS (SELECT 1 FROM backup.sqlite_schema WHERE name = 'standard_assignments')",
    )
    .fetch_one(&mut *conn)
    .await?;
    let usable: bool = sqlx::query_scalar(
        "SELECT EXISTS(SELECT 1 FROM backup.users WHERE role = 'admin' AND enabled = 1)
            AND NOT EXISTS(SELECT 1 FROM backup.settings WHERE typeof(key) != 'text' OR typeof(value) != 'text')",
    )
    .fetch_one(&mut *conn)
    .await?;
    if !compatible || !usable {
        return Err(RestoreError::InvalidBackup);
    }

    let row: RecoveryRow = sqlx::query_as(
        "SELECT key_slot, generation, wrapped_keyring, verified
         FROM backup.recovery_keyring WHERE singleton = 1 AND format = 1 AND verified = 1",
    )
    .fetch_one(&mut *conn)
    .await?;
    let keyring = unwrap_keyring(&row, key).map_err(|_| RestoreError::InvalidBackup)?;
    let mut versions = sqlx::query_as::<_, (String, i64, i64, String)>(
        "SELECT secret_id, version, generation, ciphertext FROM backup.secret_versions",
    )
    .fetch(&mut *conn);
    while let Some((id, version, generation, ciphertext)) =
        std::future::poll_fn(|cx| versions.as_mut().poll_next(cx))
            .await
            .transpose()?
    {
        if generation != row.generation {
            return Err(RestoreError::InvalidBackup);
        }
        decrypt_secret(&keyring, &id, version, generation, &ciphertext)
            .map_err(|_| RestoreError::InvalidBackup)?;
    }
    Ok((row, inventory, standards))
}

async fn replace_rows(
    conn: &mut SqliteConnection,
    inventory: bool,
    standards: bool,
) -> Result<(), sqlx::Error> {
    let mut statements = vec![
        "DELETE FROM main.queue_site_leases",
        "DELETE FROM main.queue_jobs",
        "DELETE FROM main.sessions",
        "DELETE FROM main.standard_assignments",
        "DELETE FROM main.devices",
        "DELETE FROM main.sites",
        "DELETE FROM main.users",
        "DELETE FROM main.settings",
        "DELETE FROM main.secret_versions",
        "DELETE FROM main.recovery_rotations",
        "INSERT INTO main.settings (key, value) SELECT key, value FROM backup.settings",
        "INSERT INTO main.users (id, username, password_hash, role, enabled)
             SELECT id, username, password_hash, role, enabled FROM backup.users",
        "INSERT INTO main.secret_versions (secret_id, version, state, generation, ciphertext)
             SELECT secret_id, version, state, generation, ciphertext FROM backup.secret_versions",
    ];
    if inventory {
        statements.extend([
            "INSERT INTO main.sites (id, name, location, latitude, longitude)
                 SELECT id, name, location, latitude, longitude FROM backup.sites",
            "INSERT INTO main.devices
                 (id, ip, site_id, vendor, model, role, parent_device_id, secret_id, secret_version)
                 SELECT id, ip, site_id, vendor, model, role, parent_device_id, secret_id, secret_version
                 FROM backup.devices",
        ]);
    }
    if standards {
        statements.push(
            "INSERT INTO main.standard_assignments
                 (id, scope_level, scope_id, field, value_json, secret_id, secret_version, revision, actor, at)
                 SELECT id, scope_level, scope_id, field, value_json, secret_id, secret_version, revision, actor, at
                 FROM backup.standard_assignments",
        );
    }
    for statement in statements {
        sqlx::query(statement).execute(&mut *conn).await?;
    }
    Ok(())
}
