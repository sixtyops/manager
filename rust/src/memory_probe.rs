//! Offline snapshot workload for the release memory gate.
//!
//! The bench controller runs this hidden command from the candidate image,
//! serves the fixture exports, and measures the process from the host. The
//! command reports no measurement of its own.

use std::{io, path::Path, time::Duration};

use serde_json::{Map, Value};
use sqlx::{
    SqlitePool,
    sqlite::{SqliteConnectOptions, SqliteJournalMode, SqlitePoolOptions},
};
use thiserror::Error;
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::UnixStream,
    time::{sleep, timeout},
};

use crate::{
    bootstrap::{StartupError, storage::Database},
    devices::registry::{SUPPORTED_MODELS, TNA_30X},
    recovery::{SecretStore, StoreError},
    snapshots::SnapshotError,
};

pub const COMMAND: &str = "__snapshot-memory";

const ROOT: &str = "/tmp";
const SOCKET: &str = "/bench-fixture.sock";
const READY: &[u8] = br#"{"ready":true}"#;
const RESPONSE_LIMIT: u64 = 64 << 10;
const REQUEST_ATTEMPTS: u32 = 5;
const REQUEST_TIMEOUT: Duration = Duration::from_secs(1);
/// The controller freezes the ready process before it serves the first request.
const READY_TIMEOUT: Duration = Duration::from_secs(60);

#[derive(Debug, Error)]
pub enum MemoryProbeError {
    #[error("Use exactly one config count: 100 or 200.")]
    Arguments,
    #[error("The fixture server did not return a valid response.")]
    Fixture,
    #[error("The fixture model is not in the device registry.")]
    Model,
    #[error("The workload could not use a file or socket.")]
    Io(#[from] io::Error),
    #[error("The workload database operation failed.")]
    Database(#[from] sqlx::Error),
    #[error(transparent)]
    Startup(#[from] StartupError),
    #[error(transparent)]
    Store(#[from] StoreError),
    #[error(transparent)]
    Snapshot(#[from] SnapshotError),
}

/// Run the hidden `__snapshot-memory` command until the controller stops it.
///
/// # Errors
///
/// Returns an error for an invalid count or if a fetch or snapshot write fails.
pub async fn run() -> Result<(), MemoryProbeError> {
    let mut args = std::env::args_os().skip(2);
    let count = match (args.next().as_deref().and_then(|v| v.to_str()), args.next()) {
        (Some("100"), None) => 100,
        (Some("200"), None) => 200,
        _ => return Err(MemoryProbeError::Arguments),
    };
    // Keep the store open so the host measures retained memory, and so SQLite
    // does not checkpoint the WAL that the controller verifies.
    let _store = store_configs(Path::new(ROOT), Path::new(SOCKET), count).await?;
    std::future::pending().await
}

async fn store_configs(
    root: &Path,
    socket: &Path,
    count: i64,
) -> Result<SecretStore, MemoryProbeError> {
    let store = prepare(root, count).await?;
    if timeout(READY_TIMEOUT, request(socket, "ready"))
        .await
        .map_err(|_| MemoryProbeError::Fixture)??
        != READY
    {
        return Err(MemoryProbeError::Fixture);
    }
    for device in 1..=count {
        let export = fetch(socket, &address(device)).await?;
        let _write = store.writes.lock().await;
        let mut tx = store.database.begin_with("BEGIN IMMEDIATE").await?;
        let captured_at = jiff::Timestamp::now().as_millisecond();
        store
            .save_config_snapshot(&mut tx, device, captured_at, export)
            .await?;
        tx.commit().await?;
    }
    Ok(store)
}

/// Build a migrated store with a verified keyring and `count` devices, and move
/// all setup writes out of the WAL.
async fn prepare(root: &Path, count: i64) -> Result<SecretStore, MemoryProbeError> {
    let path = root.join("bench.db");
    let migrated = Database::open(&path).await?;
    migrated.pool().close().await;
    let database = open_without_checkpoints(&path).await?;
    let store =
        SecretStore::open(database, root.join("keys"), root.join("bench.db.backups")).await?;

    let recovery_key = store.setup(false).await?;
    let mut key_file = tokio::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(root.join("bench.key"))
        .await?;
    key_file.write_all(recovery_key.as_bytes()).await?;
    key_file.flush().await?;
    sqlx::query("UPDATE recovery_keyring SET verified = 1 WHERE singleton = 1")
        .execute(&store.database)
        .await?;

    let spec = SUPPORTED_MODELS
        .iter()
        .find(|spec| spec.model == TNA_30X[0])
        .ok_or(MemoryProbeError::Model)?;
    let write = store.writes.lock().await;
    let mut tx = store.database.begin_with("BEGIN IMMEDIATE").await?;
    sqlx::query("INSERT INTO sites (id, name) VALUES (1, 'Bench')")
        .execute(&mut *tx)
        .await?;
    for device in 1..=count {
        let secret = format!("inventory.bench-{device}");
        let version = store.stage_secret_in(&mut tx, &secret, b"{}").await?;
        sqlx::query(
            "INSERT INTO devices (id, ip, site_id, vendor, model, role, secret_id, secret_version)
             VALUES (?, ?, 1, ?, ?, 'ap', ?, ?)",
        )
        .bind(device)
        .bind(address(device))
        .bind(spec.vendor.as_str())
        .bind(spec.model)
        .bind(secret)
        .bind(version)
        .execute(&mut *tx)
        .await?;
    }
    tx.commit().await?;
    drop(write);
    sqlx::query("PRAGMA wal_checkpoint(TRUNCATE)")
        .execute(&store.database)
        .await?;
    Ok(store)
}

/// Match the production pool, but leave every snapshot in the WAL so the
/// controller can prove that this run wrote it.
async fn open_without_checkpoints(path: &Path) -> Result<SqlitePool, sqlx::Error> {
    let options = SqliteConnectOptions::new()
        .filename(path)
        .journal_mode(SqliteJournalMode::Wal)
        .busy_timeout(Duration::from_secs(5))
        .pragma("wal_autocheckpoint", "0");
    SqlitePoolOptions::new()
        .max_connections(4)
        .connect_with(options)
        .await
}

fn address(device: i64) -> String {
    format!("192.0.2.{device}")
}

/// The controller drops a request that misses its short window, so retry a few times.
async fn fetch(socket: &Path, address: &str) -> Result<Map<String, Value>, MemoryProbeError> {
    for _ in 0..REQUEST_ATTEMPTS {
        if let Ok(Ok(body)) = timeout(REQUEST_TIMEOUT, request(socket, address)).await
            && let Ok(export) = serde_json::from_slice(&body)
        {
            return Ok(export);
        }
        sleep(Duration::from_millis(20)).await;
    }
    Err(MemoryProbeError::Fixture)
}

async fn request(socket: &Path, message: &str) -> io::Result<Vec<u8>> {
    let mut stream = UnixStream::connect(socket).await?;
    stream.write_all(message.as_bytes()).await?;
    stream.shutdown().await?;
    let mut body = Vec::new();
    stream.take(RESPONSE_LIMIT).read_to_end(&mut body).await?;
    Ok(body)
}

#[cfg(test)]
#[path = "memory_probe/tests.rs"]
mod tests;
