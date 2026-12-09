use std::path::{Path, PathBuf};

use tempfile::Builder;
use tokio::{fs::File, task::spawn_blocking};

use crate::recovery::{Audit, AuditEvent, SecretStore, StoreError, sqlite_path, sync_directory};

impl SecretStore {
    /// Export a consistent SQLite snapshot. Retry with the same positive operation ID.
    ///
    /// # Errors
    ///
    /// Returns an error if recovery is unverified or the export cannot be committed.
    pub async fn export(&self, operation_id: i64, audit: &impl Audit) -> Result<i64, StoreError> {
        if operation_id <= 0 {
            return Err(StoreError::InvalidOperation);
        }
        let _write = self.writes.lock().await;
        if self.backup_exists(operation_id).await? {
            self.open_export(operation_id).await?;
            return Ok(operation_id);
        }
        self.verified_keyring(&mut *self.database.acquire().await?)
            .await?;

        let directory = self.backup_dir.clone();
        let staging =
            spawn_blocking(move || Builder::new().prefix(".export-").tempfile_in(directory))
                .await??;
        sqlx::query("VACUUM INTO ?")
            .bind(sqlite_path(staging.path())?)
            .execute(&self.database)
            .await?;
        let destination = backup_path(&self.backup_dir, operation_id);
        spawn_blocking(move || {
            staging.as_file().sync_all()?;
            staging.persist(&destination).map_err(|error| error.error)?;
            sync_directory(destination.parent().unwrap_or(Path::new(".")))
        })
        .await??;

        let mut tx = self.database.begin().await?;
        sqlx::query("INSERT INTO backup_exports (operation_id) VALUES (?)")
            .bind(operation_id)
            .execute(&mut *tx)
            .await?;
        audit
            .record(
                &mut tx,
                AuditEvent::BackupReady {
                    backup_id: operation_id,
                },
            )
            .await?;
        tx.commit().await?;
        Ok(operation_id)
    }

    /// Open a committed Manager export for streaming.
    ///
    /// # Errors
    ///
    /// Returns an error if SQLite has no publication record or the file is unavailable.
    pub async fn open_export(&self, backup_id: i64) -> Result<File, StoreError> {
        if !self.backup_exists(backup_id).await? {
            return Err(StoreError::Unavailable);
        }
        Ok(File::open(backup_path(&self.backup_dir, backup_id)).await?)
    }

    async fn backup_exists(&self, backup_id: i64) -> Result<bool, sqlx::Error> {
        sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM backup_exports WHERE operation_id = ?)")
            .bind(backup_id)
            .fetch_one(&self.database)
            .await
    }
}

fn backup_path(directory: &Path, id: i64) -> PathBuf {
    directory.join(format!("backup-{id}.db"))
}
