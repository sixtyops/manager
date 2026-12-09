use std::{
    future::{Future, IntoFuture},
    io,
    time::Duration,
};

use axum::{Router, routing::get};
use thiserror::Error;
use tokio::{
    net::TcpListener,
    sync::oneshot,
    time::{Instant, timeout_at},
};

use crate::{ConfigError, config::Config, health};

pub(crate) mod storage;

const HTTP_DRAIN_TIMEOUT: Duration = Duration::from_secs(5);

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
    /// The configured database contains tables without Manager migration history.
    #[error(
        "Refusing to use database: it contains tables but has no _sqlx_migrations table. Choose a new Rust database file."
    )]
    ForeignDatabase,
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
    /// Active HTTP connections did not close before the shutdown deadline.
    #[error("The HTTP shutdown deadline expired.")]
    ShutdownDeadline,
}

/// Load configuration, migrate SQLite, and serve HTTP until shutdown.
///
/// Startup can create the database directory and write migrations to SQLite.
///
/// # Errors
///
/// Returns an error if startup or HTTP service fails, or if the drain deadline expires.
pub async fn serve() -> Result<(), StartupError> {
    let config = Config::load().await?;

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
    let shutdown = async move {
        #[cfg(unix)]
        tokio::select! {
            _ = terminate.recv() => {},
            result = tokio::signal::ctrl_c() => log_signal_error(result),
        }
        #[cfg(not(unix))]
        log_signal_error(tokio::signal::ctrl_c().await);
    };
    serve_until_shutdown(listener, app, shutdown, HTTP_DRAIN_TIMEOUT).await
}

async fn serve_until_shutdown(
    listener: TcpListener,
    app: Router,
    shutdown: impl Future<Output = ()>,
    drain_timeout: Duration,
) -> Result<(), StartupError> {
    let (start_drain, drain_requested) = oneshot::channel();
    let server = axum::serve(listener, app)
        .with_graceful_shutdown(async {
            let _ = drain_requested.await;
        })
        .into_future();
    tokio::pin!(server);

    tokio::select! {
        result = &mut server => result.map_err(StartupError::Serve),
        () = shutdown => {
            let deadline = Instant::now() + drain_timeout;
            let _ = start_drain.send(());
            timeout_at(deadline, server)
                .await
                .map_err(|_| StartupError::ShutdownDeadline)?
                .map_err(StartupError::Serve)
        }
    }
}

fn log_signal_error(result: io::Result<()>) {
    if let Err(error) = result {
        tracing::error!(%error, "shutdown.signal_failed");
    }
}

#[cfg(test)]
mod tests {
    use std::{future::pending, sync::Arc};

    use tokio::{io::AsyncWriteExt, net::TcpStream, sync::Notify, time::timeout};

    use super::*;

    #[tokio::test]
    async fn shutdown_deadline_bounds_a_stalled_http_request() -> io::Result<()> {
        let listener = TcpListener::bind("127.0.0.1:0").await?;
        let address = listener.local_addr()?;
        let started = Arc::new(Notify::new());
        let request_started = Arc::clone(&started);
        let app = Router::new().route(
            "/",
            get(move || async move {
                request_started.notify_one();
                pending::<()>().await;
            }),
        );
        let (request_shutdown, shutdown_requested) = oneshot::channel();
        let server = serve_until_shutdown(
            listener,
            app,
            async { shutdown_requested.await.unwrap() },
            Duration::from_millis(100),
        );
        let stalled_request = async {
            let mut stream = TcpStream::connect(address).await.unwrap();
            stream
                .write_all(b"GET / HTTP/1.1\r\nHost: localhost\r\n\r\n")
                .await
                .unwrap();
            started.notified().await;
            request_shutdown.send(()).unwrap();
            pending::<()>().await;
        };
        let result = timeout(Duration::from_secs(5), async {
            tokio::select! {
                result = server => result,
                () = stalled_request => unreachable!(),
            }
        })
        .await
        .expect("HTTP server must stop after the drain deadline");
        assert!(matches!(result, Err(StartupError::ShutdownDeadline)));
        Ok(())
    }
}
