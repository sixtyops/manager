use std::{collections::HashSet, fs, io, os::unix::fs::PermissionsExt};

use rustix::fs::{CWD, RenameFlags, renameat_with};
use tempfile::Builder;
use tokio::{fs::File, task::spawn_blocking};

use crate::recovery::{Audit, AuditEvent, SecretStore, StoreError, prune_files, sync_directory};

const STAGING_PREFIX: &str = ".export-";

impl SecretStore {
    /// Export a consistent SQLite snapshot. Retry with the same positive operation ID.
    /// Once admitted, publication continues if the caller disconnects.
    ///
    /// # Errors
    ///
    /// Returns an error if recovery is unverified or the export cannot be committed.
    pub async fn export(
        &self,
        operation_id: i64,
        audit: impl Audit + Send + 'static,
    ) -> Result<i64, StoreError> {
        if operation_id <= 0 {
            return Err(StoreError::InvalidOperation);
        }
        let write = self.writes.clone().lock_owned().await;
        let store = self.clone();
        tokio::spawn(async move {
            let _write = write;
            let result = store.publish_export(operation_id, audit).await;
            if result.is_err() {
                store.reconcile_exports().await?;
            }
            result
        })
        .await?
    }

    async fn publish_export(
        &self,
        operation_id: i64,
        audit: impl Audit,
    ) -> Result<i64, StoreError> {
        if self.backup_exists(operation_id).await? {
            self.open_export(operation_id).await?;
            return Ok(operation_id);
        }
        self.verified_keyring(&mut *self.database.acquire().await?)
            .await?;

        let directory = self.backup_dir.clone();
        let staging = spawn_blocking(move || {
            Builder::new()
                .prefix(STAGING_PREFIX)
                .permissions(fs::Permissions::from_mode(0o700))
                .tempdir_in(directory)
        })
        .await??;
        let snapshot = staging.path().join("snapshot.db");
        sqlx::query("VACUUM INTO ?")
            .bind(snapshot.to_str().ok_or(StoreError::InvalidDirectory)?)
            .execute(&self.database)
            .await?;
        let directory = self.backup_dir.clone();
        spawn_blocking(move || {
            let file = fs::File::open(&snapshot)?;
            file.set_permissions(fs::Permissions::from_mode(0o600))?;
            file.sync_all()?;
            renameat_with(
                CWD,
                &snapshot,
                CWD,
                directory.join(backup_name(operation_id)),
                RenameFlags::NOREPLACE,
            )
            .map_err(io::Error::from)?;
            sync_directory(&directory)?;
            staging.close()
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
        Ok(File::open(self.backup_dir.join(backup_name(backup_id))).await?)
    }

    pub(crate) async fn reconcile_exports(&self) -> Result<(), StoreError> {
        let committed: HashSet<_> =
            sqlx::query_scalar::<_, i64>("SELECT operation_id FROM backup_exports")
                .fetch_all(&self.database)
                .await?
                .into_iter()
                .map(backup_name)
                .collect();
        prune_files(self.backup_dir.clone(), Some(STAGING_PREFIX), move |name| {
            is_backup_name(name) && !committed.contains(name)
        })
        .await
    }

    async fn backup_exists(&self, backup_id: i64) -> Result<bool, sqlx::Error> {
        sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM backup_exports WHERE operation_id = ?)")
            .bind(backup_id)
            .fetch_one(&self.database)
            .await
    }
}

fn backup_name(id: i64) -> String {
    format!("backup-{id}.db")
}

fn is_backup_name(name: &str) -> bool {
    name.strip_prefix("backup-")
        .and_then(|name| name.strip_suffix(".db"))
        .is_some_and(|id| id.parse::<i64>().is_ok_and(|id| id > 0))
}
