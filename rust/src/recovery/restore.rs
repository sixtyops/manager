use std::{
    future::poll_fn,
    path::{Path, PathBuf},
    sync::Arc,
};

use sqlx::{Connection, SqliteConnection, migrate::Migrate, sqlite::SqliteConnectOptions};
use tempfile::TempPath;
use thiserror::Error;
use url::Url;
use zeroize::Zeroizing;

use crate::{
    auth::usable_login,
    bootstrap::storage::MIGRATIONS,
    queue::backup::{BackupOutcome, MAX_BACKUP_RECORDS, retry_cutoff, retry_latest, valid_key},
    secrets::decrypt_secret,
};

use super::{RecoveryRow, SecretStore, StoreError, unwrap_keyring};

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
    #[error("Resolve the active configuration attempt before restoring Manager.")]
    ActiveAttempt,
    #[error(transparent)]
    Store(#[from] StoreError),
}

impl From<sqlx::Error> for RestoreError {
    fn from(error: sqlx::Error) -> Self {
        Self::Store(error.into())
    }
}

impl SecretStore {
    pub(super) async fn validate_backup(
        &self,
        backup_id: i64,
        key: Option<Zeroizing<String>>,
    ) -> Result<i64, RestoreError> {
        if backup_id <= 0 {
            return Err(StoreError::InvalidOperation.into());
        }
        let key = key
            .filter(|key| !key.is_empty())
            .ok_or(RestoreError::MissingKey)?;
        let (path, _upload) = self.backup_path(backup_id).await?;
        Ok(
            validate(&path, &key, jiff::Timestamp::now().as_millisecond())
                .await?
                .generation,
        )
    }

    pub(super) async fn backup_path(
        &self,
        backup_id: i64,
    ) -> Result<(PathBuf, Option<Arc<TempPath>>), StoreError> {
        let upload = self
            .upload
            .lock()
            .await
            .as_ref()
            .filter(|(id, _)| *id == backup_id)
            .map(|(_, path)| Arc::clone(path));
        let path = if let Some(upload) = &upload {
            let path: &Path = upload.as_ref().as_ref();
            path.to_owned()
        } else {
            self.export_path(backup_id).await?
        };
        Ok((path, upload))
    }
}

pub(super) async fn attach(conn: &mut SqliteConnection, path: &Path) -> Result<(), RestoreError> {
    let mut uri = Url::from_file_path(path).map_err(|()| RestoreError::InvalidBackup)?;
    uri.set_query(Some("mode=ro&immutable=1"));
    sqlx::query("ATTACH DATABASE ? AS backup")
        .bind(uri.as_str())
        .execute(conn)
        .await?;
    Ok(())
}

pub(super) async fn validate(
    path: &Path,
    key: &str,
    now: i64,
) -> Result<RecoveryRow, RestoreError> {
    validate_file(path, key, now)
        .await
        .map_err(|_| RestoreError::InvalidBackup)
}

async fn validate_file(path: &Path, key: &str, now: i64) -> Result<RecoveryRow, RestoreError> {
    let options = SqliteConnectOptions::new()
        .in_memory(true)
        .pragma("trusted_schema", "OFF");
    let mut conn = SqliteConnection::connect_with(&options).await?;
    attach(&mut conn, path).await?;
    validate_schema(&mut conn).await?;
    if crate::executor::backup_has_active(&mut conn).await? {
        return Err(RestoreError::InvalidBackup);
    }
    let integrity: String = sqlx::query_scalar("PRAGMA backup.integrity_check(1)")
        .fetch_one(&mut conn)
        .await?;
    if integrity != "ok"
        || sqlx::query("PRAGMA backup.foreign_key_check")
            .fetch_optional(&mut conn)
            .await?
            .is_some()
        || !usable_store(&mut conn).await?
    {
        return Err(RestoreError::InvalidBackup);
    }

    let row: RecoveryRow = sqlx::query_as(
        "SELECT key_slot, generation, wrapped_keyring, verified
         FROM backup.recovery_keyring WHERE singleton = 1 AND format = 1 AND verified = 1",
    )
    .fetch_one(&mut conn)
    .await?;
    let keyring = unwrap_keyring(&row, key).map_err(|_| RestoreError::InvalidBackup)?;
    let mut versions = sqlx::query_as::<_, (String, i64, i64, String)>(
        "SELECT secret_id, version, generation, ciphertext FROM backup.secret_versions",
    )
    .fetch(&mut conn);
    while let Some((id, version, generation, ciphertext)) =
        poll_fn(|cx| versions.as_mut().poll_next(cx))
            .await
            .transpose()?
    {
        if generation != row.generation {
            return Err(RestoreError::InvalidBackup);
        }
        decrypt_secret(&keyring, &id, version, generation, &ciphertext)
            .map_err(|_| RestoreError::InvalidBackup)?;
    }
    drop(versions);
    crate::snapshots::validate_backup(&mut conn, row.generation, &keyring)
        .await
        .map_err(|_| RestoreError::InvalidBackup)?;
    if has_backup_jobs(&mut conn).await? {
        validate_backup_jobs(&mut conn, now).await?;
    }
    Ok(row)
}

pub(super) async fn has_backup_jobs(conn: &mut SqliteConnection) -> sqlx::Result<bool> {
    sqlx::query_scalar("SELECT EXISTS (SELECT 1 FROM backup._sqlx_migrations WHERE version = 18)")
        .fetch_one(conn)
        .await
}

async fn validate_backup_jobs(conn: &mut SqliteConnection, now: i64) -> Result<(), RestoreError> {
    let mut rows = sqlx::query_as::<
        _,
        (
            i64,
            String,
            String,
            Option<String>,
            Option<String>,
            bool,
            bool,
        ),
    >(
        "SELECT b.device_id, q.operation_key, q.state, b.result, s.config_hash,
                q.created_at > ?1 OR q.updated_at > ?1,
                d.id IS NOT NULL AND q.updated_at > ?2
         FROM backup.queue_backup_jobs b JOIN backup.queue_jobs q ON q.id = b.job_id
         LEFT JOIN backup.devices d ON d.id = b.device_id
         LEFT JOIN backup.config_snapshots s
           ON s.device_id = b.device_id AND s.id = json_extract(b.result, '$.id')",
    )
    .bind(retry_latest(now))
    .bind(retry_cutoff(now))
    .fetch(conn);
    let mut count = 0;
    while let Some((device, key, state, result, hash, too_new, replay)) =
        poll_fn(|cx| rows.as_mut().poll_next(cx))
            .await
            .transpose()?
    {
        if too_new {
            return Err(RestoreError::InvalidBackup);
        }
        let Some(result) = result else {
            if !matches!(state.as_str(), "claimed" | "failed") {
                return Err(RestoreError::InvalidBackup);
            }
            continue;
        };
        let outcome: BackupOutcome =
            serde_json::from_str(&result).map_err(|_| RestoreError::InvalidBackup)?;
        if outcome.state() != state {
            return Err(RestoreError::InvalidBackup);
        }
        if !replay {
            continue;
        }
        count += 1;
        // Snapshot validation has already authenticated the device, ID and hash.
        if count > MAX_BACKUP_RECORDS
            || !valid_key(device, &key)
            || matches!(outcome, BackupOutcome::Saved(saved)
                if saved.id <= 0 || hash.as_deref() != Some(&saved.config_hash))
        {
            return Err(RestoreError::InvalidBackup);
        }
    }
    Ok(())
}

async fn validate_schema(conn: &mut SqliteConnection) -> Result<(), RestoreError> {
    conn.ensure_migrations_table(&MIGRATIONS.table_name)
        .await
        .map_err(|_| RestoreError::InvalidBackup)?;
    let ledger_matches: bool = sqlx::query_scalar(
        "SELECT EXISTS (
             SELECT type, name, tbl_name, sql FROM backup.sqlite_schema
             INTERSECT SELECT type, name, tbl_name, sql FROM main.sqlite_schema
         )",
    )
    .fetch_one(&mut *conn)
    .await?;
    if !ledger_matches {
        return Err(RestoreError::InvalidBackup);
    }
    let migrations = &MIGRATIONS.migrations;
    let limit = i64::try_from(migrations.len() + 1).map_err(|_| RestoreError::InvalidBackup)?;
    let applied: Vec<(i64, bool, Vec<u8>)> = sqlx::query_as(
        "SELECT version, success = 1, checksum FROM backup._sqlx_migrations ORDER BY version LIMIT ?",
    )
    .bind(limit)
    .fetch_all(&mut *conn)
    .await?;
    let last_version = applied
        .last()
        .map(|(version, _, _)| *version)
        .filter(|version| *version >= 4)
        .ok_or(RestoreError::InvalidBackup)?;
    // Migrations 0012 and 0018 landed after newer migrations.
    let declared: Vec<_> = migrations
        .iter()
        .take_while(|migration| migration.version <= last_version)
        .filter(|migration| {
            !matches!(migration.version, 12 | 18)
                || applied
                    .iter()
                    .any(|(version, _, _)| *version == migration.version)
        })
        .collect();
    if declared.len() != applied.len()
        || declared
            .iter()
            .zip(&applied)
            .any(|(migration, (version, success, checksum))| {
                !success
                    || *version != migration.version
                    || *checksum != migration.checksum.as_ref()
            })
    {
        return Err(RestoreError::InvalidBackup);
    }
    for migration in declared {
        sqlx::raw_sql(migration.sql.clone())
            .execute(&mut *conn)
            .await?;
    }
    let matches: bool = sqlx::query_scalar(
        "WITH expected AS (SELECT type, name, tbl_name, sql FROM main.sqlite_schema),
              actual AS (SELECT type, name, tbl_name, sql FROM backup.sqlite_schema)
         SELECT NOT EXISTS (SELECT * FROM expected EXCEPT SELECT * FROM actual)
            AND NOT EXISTS (SELECT * FROM actual EXCEPT SELECT * FROM expected)",
    )
    .fetch_one(&mut *conn)
    .await?;
    if !matches {
        return Err(RestoreError::InvalidBackup);
    }
    Ok(())
}

async fn usable_store(conn: &mut SqliteConnection) -> Result<bool, sqlx::Error> {
    let valid_settings: bool = sqlx::query_scalar(
        "SELECT NOT EXISTS (
            SELECT 1 FROM backup.settings WHERE typeof(key) != 'text' OR typeof(value) != 'text'
         )",
    )
    .fetch_one(&mut *conn)
    .await?;
    if !valid_settings {
        return Ok(false);
    }
    let mut users = sqlx::query_as::<_, (String, String)>(
        "SELECT username, password_hash FROM backup.users
         WHERE role = 'admin' AND enabled = 1
           AND typeof(username) = 'text' AND typeof(password_hash) = 'text'",
    )
    .fetch(conn);
    while let Some((username, hash)) = poll_fn(|cx| users.as_mut().poll_next(cx))
        .await
        .transpose()?
    {
        if usable_login(&username, &Zeroizing::new(hash)) {
            return Ok(true);
        }
    }
    Ok(false)
}

#[cfg(test)]
mod tests {
    use sqlx::migrate::Migrator;

    use super::*;

    #[tokio::test]
    async fn accepts_catalogs_created_by_embedded_migrations()
    -> Result<(), Box<dyn std::error::Error>> {
        let directory = tempfile::tempdir()?;
        for (catalog_index, migrations) in [
            Migrator::with_migrations(
                MIGRATIONS
                    .iter()
                    .take_while(|migration| migration.version <= 4)
                    .cloned()
                    .collect(),
            ),
            Migrator::with_migrations(
                MIGRATIONS
                    .iter()
                    .filter(|migration| migration.version < 20 && migration.version != 12)
                    .cloned()
                    .collect(),
            ),
            Migrator::with_migrations(
                MIGRATIONS
                    .iter()
                    .take_while(|migration| migration.version < 20)
                    .cloned()
                    .collect(),
            ),
            Migrator::with_migrations(
                MIGRATIONS
                    .iter()
                    .filter(|migration| migration.version != 18)
                    .cloned()
                    .collect(),
            ),
            Migrator::with_migrations(
                MIGRATIONS
                    .iter()
                    .take_while(|migration| migration.version < 36)
                    .cloned()
                    .collect(),
            ),
            Migrator::with_migrations(
                MIGRATIONS
                    .iter()
                    .take_while(|migration| migration.version < 37)
                    .cloned()
                    .collect(),
            ),
            Migrator::with_migrations(
                MIGRATIONS
                    .iter()
                    .take_while(|migration| migration.version <= 50)
                    .cloned()
                    .collect(),
            ),
            Migrator::with_migrations(MIGRATIONS.iter().cloned().collect()),
        ]
        .into_iter()
        .enumerate()
        {
            let backup = tempfile::NamedTempFile::new_in(directory.path())?;
            let mut source = SqliteConnection::connect_with(
                &SqliteConnectOptions::new().filename(backup.path()),
            )
            .await?;
            migrations.run(&mut source).await?;
            source.close().await?;

            let mut uri =
                Url::from_file_path(backup.path()).map_err(|()| RestoreError::InvalidBackup)?;
            uri.set_query(Some("mode=ro&immutable=1"));
            let mut scratch = SqliteConnection::connect_with(
                &SqliteConnectOptions::new()
                    .in_memory(true)
                    .pragma("trusted_schema", "OFF"),
            )
            .await?;
            sqlx::query("ATTACH DATABASE ? AS backup")
                .bind(uri.as_str())
                .execute(&mut scratch)
                .await?;
            validate_schema(&mut scratch)
                .await
                .map_err(|error| format!("catalog {catalog_index}: {error}"))?;
        }
        Ok(())
    }
}
