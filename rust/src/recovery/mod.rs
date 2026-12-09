//! Recovery setup and the private store for device secrets.

mod activation;
mod files;
mod restore;
mod rotation;
pub(crate) mod web;

use std::{path::PathBuf, sync::Arc};

use fernet::{Fernet, MultiFernet};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use sqlx::{SqliteConnection, SqlitePool};
use thiserror::Error;
use tokio::sync::{Mutex, Semaphore};
use zeroize::Zeroizing;

use crate::auth::Admin;

pub(crate) use files::{prune_files, sync_directory};

#[derive(Debug, Error)]
pub enum StoreError {
    #[error("Verify the saved recovery key first.")]
    Unverified,
    #[error("Recovery setup already exists.")]
    AlreadyConfigured,
    #[error("Check the recovery key and store integrity.")]
    Authentication,
    #[error(
        "Use separate service key and backup directories with mode 0700 owned by the Manager user."
    )]
    InvalidDirectory,
    #[error("The secret version or backup is unavailable.")]
    Unavailable,
    #[error("The operation ID must be positive.")]
    InvalidOperation,
    #[error("Manager could not use a recovery file.")]
    File(#[from] std::io::Error),
    #[error("Manager could not complete recovery file work.")]
    FileTask(#[from] tokio::task::JoinError),
    #[error("The recovery database operation failed.")]
    Database(#[from] sqlx::Error),
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum RecoveryStatus {
    Unconfigured,
    Unverified,
    Verified,
}

#[derive(Clone)]
pub struct SecretStore {
    pub(crate) database: SqlitePool,
    pub(crate) writes: Arc<Mutex<()>>,
    pub(crate) backup_dir: PathBuf,
    upload: Arc<Mutex<restore::StagedUpload>>,
    backup_permit: Arc<Semaphore>,
    key_dir: PathBuf,
    pub(crate) slot_readers: Arc<tokio::sync::RwLock<()>>,
    #[cfg(test)]
    rotation_pause: Option<Arc<tokio::sync::Barrier>>,
}

#[derive(sqlx::FromRow)]
struct RecoveryRow {
    key_slot: String,
    generation: i64,
    wrapped_keyring: String,
    verified: bool,
}

#[derive(Serialize, Deserialize)]
struct Keyring {
    generation: i64,
    keys: Vec<Zeroizing<String>>,
}

impl SecretStore {
    /// Open the migrated store and authenticate the committed service key slot.
    ///
    /// # Errors
    ///
    /// Returns an error for invalid directories, missing keys, or an unreadable store.
    pub async fn open(
        database: SqlitePool,
        key_dir: PathBuf,
        backup_dir: PathBuf,
    ) -> Result<Self, StoreError> {
        let (key_dir, backup_dir) = files::prepare_directories(key_dir, backup_dir).await?;
        let store = Self {
            database,
            writes: Arc::new(Mutex::new(())),
            backup_dir,
            upload: Arc::default(),
            backup_permit: Arc::new(Semaphore::new(1)),
            key_dir,
            slot_readers: Arc::default(),
            #[cfg(test)]
            rotation_pause: None,
        };
        store.reconcile_slots().await?;
        store.reconcile_exports().await?;
        prune_files(
            store.backup_dir.clone(),
            Some(restore::UPLOAD_PREFIX),
            |_| false,
        )
        .await?;
        if let Some(row) = recovery_row(&mut *store.database.acquire().await?).await? {
            store.service_keyring(&row).await?;
        }
        Ok(store)
    }

    /// Read back the committed setup state.
    ///
    /// # Errors
    ///
    /// Returns a database error if SQLite cannot read the state.
    pub async fn status(&self) -> Result<RecoveryStatus, StoreError> {
        Ok(
            match recovery_row(&mut *self.database.acquire().await?).await? {
                None => RecoveryStatus::Unconfigured,
                Some(row) if row.verified => RecoveryStatus::Verified,
                Some(_) => RecoveryStatus::Unverified,
            },
        )
    }

    /// Create setup and return the recovery key once. Reset requires explicit confirmation.
    /// Once admitted, setup and its file cleanup continue if the caller disconnects.
    ///
    /// # Errors
    ///
    /// Returns an error if setup exists or if the file or database write fails.
    pub async fn setup(&self, reset_unverified: bool) -> Result<Zeroizing<String>, StoreError> {
        let write = self.writes.clone().lock_owned().await;
        let store = self.clone();
        tokio::spawn(async move {
            let _write = write;
            let result = store.create_setup(reset_unverified).await;
            store.reconcile_slots().await?;
            result
        })
        .await?
    }

    async fn create_setup(&self, reset_unverified: bool) -> Result<Zeroizing<String>, StoreError> {
        let mut tx = self.database.begin_with("BEGIN IMMEDIATE").await?;
        let previous = recovery_row(&mut tx).await?;
        if previous
            .as_ref()
            .is_some_and(|row| row.verified || !reset_unverified)
        {
            return Err(StoreError::AlreadyConfigured);
        }
        let recovery_key = Zeroizing::new(Fernet::generate_key());
        let keyring = Keyring {
            generation: 1,
            keys: vec![Zeroizing::new(Fernet::generate_key())],
        };
        let wrapped_keyring = wrap_keyring(&recovery_key, &keyring)?;
        let slot = files::write_slot(self.key_dir.clone(), recovery_key.clone()).await?;
        sqlx::query(
            "INSERT INTO recovery_keyring VALUES (1, 1, ?, 1, ?, 0)
                     ON CONFLICT(singleton) DO UPDATE SET key_slot = excluded.key_slot,
                         wrapped_keyring = excluded.wrapped_keyring",
        )
        .bind(slot)
        .bind(wrapped_keyring)
        .execute(&mut *tx)
        .await?;
        tx.commit().await?;
        Ok(recovery_key)
    }

    async fn reconcile_slots(&self) -> Result<(), StoreError> {
        let active: Option<String> = sqlx::query_scalar("SELECT key_slot FROM recovery_keyring")
            .fetch_optional(&self.database)
            .await?;
        prune_files(self.key_dir.clone(), None, move |name| {
            files::is_key_slot(name) && active.as_deref() != Some(name)
        })
        .await
    }

    /// Authenticate the supplied key and commit verification with its audit event.
    ///
    /// # Errors
    ///
    /// Returns an error if setup or the service copy is invalid, or the write fails.
    pub(crate) async fn verify(&self, supplied: &str, admin: &Admin) -> Result<(), StoreError> {
        let _write = self.writes.lock().await;
        let mut tx = self.database.begin_with("BEGIN IMMEDIATE").await?;
        let row = recovery_row(&mut tx).await?.ok_or(StoreError::Unverified)?;
        unwrap_keyring(&row, supplied)?;
        self.service_keyring(&row).await?;
        if !row.verified {
            sqlx::query("UPDATE recovery_keyring SET verified = 1 WHERE singleton = 1")
                .execute(&mut *tx)
                .await?;
            admin
                .record(&mut tx, "recovery.key_verified", row.generation)
                .await?;
        }
        tx.commit().await?;
        Ok(())
    }

    pub(crate) async fn verified_keyring(
        &self,
        connection: &mut SqliteConnection,
    ) -> Result<(i64, MultiFernet), StoreError> {
        let row = recovery_row(connection)
            .await?
            .filter(|row| row.verified)
            .ok_or(StoreError::Unverified)?;
        Ok((row.generation, self.service_keyring(&row).await?))
    }

    pub(crate) async fn snapshot_keys(
        &self,
        connection: &mut SqliteConnection,
    ) -> Result<(i64, MultiFernet, Zeroizing<[u8; 32]>), StoreError> {
        let row = recovery_row(connection)
            .await?
            .filter(|row| row.verified)
            .ok_or(StoreError::Unverified)?;
        let recovery_key = files::read_slot(&self.key_dir, &row.key_slot).await?;
        let keyring = unwrap_keyring(&row, &recovery_key)?;
        let comparison_key = Sha256::new()
            .chain_update(b"manager.snapshot-comparison.v1:")
            .chain_update(recovery_key.as_bytes())
            .finalize();
        Ok((
            row.generation,
            keyring,
            Zeroizing::new(comparison_key.into()),
        ))
    }

    async fn service_keyring(&self, row: &RecoveryRow) -> Result<MultiFernet, StoreError> {
        let key = files::read_slot(&self.key_dir, &row.key_slot).await?;
        unwrap_keyring(row, &key)
    }
}

async fn recovery_row(
    connection: &mut SqliteConnection,
) -> Result<Option<RecoveryRow>, sqlx::Error> {
    sqlx::query_as(
        "SELECT key_slot, generation, wrapped_keyring, verified
                    FROM recovery_keyring WHERE singleton = 1 AND format = 1",
    )
    .fetch_optional(connection)
    .await
}

fn wrap_keyring(key: &str, keyring: &Keyring) -> Result<String, StoreError> {
    let wrapper = Fernet::new(key).ok_or(StoreError::Authentication)?;
    let serialized =
        Zeroizing::new(serde_json::to_vec(keyring).map_err(|_| StoreError::Authentication)?);
    Ok(wrapper.encrypt(&serialized))
}

fn unwrap_keyring(row: &RecoveryRow, key: &str) -> Result<MultiFernet, StoreError> {
    let wrapper = Fernet::new(key).ok_or(StoreError::Authentication)?;
    let data = Zeroizing::new(
        wrapper
            .decrypt(&row.wrapped_keyring)
            .map_err(|_| StoreError::Authentication)?,
    );
    let keyring: Keyring = serde_json::from_slice(&data).map_err(|_| StoreError::Authentication)?;
    if keyring.generation != row.generation || keyring.keys.is_empty() {
        return Err(StoreError::Authentication);
    }
    let keys = keyring
        .keys
        .iter()
        .map(|key| Fernet::new(key))
        .collect::<Option<Vec<_>>>()
        .ok_or(StoreError::Authentication)?;
    Ok(MultiFernet::new(keys))
}

#[cfg(test)]
#[path = "../snapshots/tests.rs"]
pub(crate) mod snapshot_tests;
#[cfg(test)]
mod tests;
