use std::io;

use axum::{Router, routing::get};
use thiserror::Error;
use tokio::net::TcpListener;

use crate::{ConfigError, config::Config, health};

pub(crate) mod storage;

/// The stage at which Manager stopped during startup or service.
#[derive(Debug, Error)]
pub enum StartupError {
    /// A configuration source contained an error.
    #[error("Invalid Manager configuration: {0}")]
    Config(#[from] ConfigError),
    /// The database directory could not be created.
    #[error("Cannot create the Manager database directory: {0}")]
    CreateDatabaseDirectory(#[source] io::Error),
    /// SQLite could not open the database.
    #[error("Cannot connect to the Manager database: {0}")]
    Connect(#[source] sqlx::Error),
    /// SQLite could not verify or apply a migration.
    #[error("Database migration failed: {0}")]
    Migrate(#[source] sqlx::migrate::MigrateError),
    /// Manager could not register a shutdown signal.
    #[error("Cannot register the shutdown signal: {0}")]
    Signal(#[source] io::Error),
    /// The configured address could not be bound.
    #[error("Cannot bind the Manager listener: {0}")]
    Bind(#[source] io::Error),
    /// The listener stopped due to an I/O error.
    #[error("The Manager listener failed: {0}")]
    Serve(#[source] io::Error),
}

/// Load configuration, migrate SQLite, and serve HTTP until shutdown.
///
/// Startup can create the database directory and write migrations to SQLite.
///
/// # Errors
///
/// Returns an error if configuration, database startup, or HTTP startup fails.
pub async fn serve() -> Result<(), StartupError> {
    let config = Config::load()?;

    #[cfg(unix)]
    let mut terminate = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())
        .map_err(StartupError::Signal)?;

    let database = storage::Database::open(&config.db_path).await?;
    let listener = TcpListener::bind(config.bind_address())
        .await
        .map_err(StartupError::Bind)?;
    let app = Router::new()
        .route("/healthz", get(health::check))
        .with_state(database);
    axum::serve(listener, app)
        .with_graceful_shutdown(async move {
            #[cfg(unix)]
            tokio::select! {
                _ = terminate.recv() => {},
                result = tokio::signal::ctrl_c() => log_signal_error(result),
            }
            #[cfg(not(unix))]
            log_signal_error(tokio::signal::ctrl_c().await);
        })
        .await
        .map_err(StartupError::Serve)
}

fn log_signal_error(result: io::Result<()>) {
    if let Err(error) = result {
        tracing::error!(%error, "shutdown.signal_failed");
    }
}
