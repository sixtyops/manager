use std::{
    future::{Future, IntoFuture},
    io,
    net::SocketAddr,
    sync::Arc,
    time::Duration,
};

use axum::{Router, routing::get};
use thiserror::Error;
use tokio::{
    net::TcpListener,
    sync::oneshot,
    time::{Instant, timeout_at},
};

use crate::{ConfigError, auth, config::Config, health, recovery};

#[path = "../inventory/mod.rs"]
pub(crate) mod inventory;
pub(crate) mod storage;

const HTTP_DRAIN_TIMEOUT: Duration = Duration::from_secs(5);

/// The stage at which Manager stopped during startup or service.
#[derive(Debug, Error)]
pub enum StartupError {
    /// A configuration source contained an error.
    #[error("Invalid Manager configuration: {0}")]
    Config(#[from] ConfigError),
    /// The database path could not be prepared with private permissions.
    #[error("Cannot prepare the Manager database path: {0}")]
    DatabasePath(#[source] io::Error),
    /// SQLite could not open the database.
    #[error("Cannot connect to the Manager database: {0}")]
    Connect(#[source] sqlx::Error),
    /// SQLite could not verify or apply a migration.
    #[error("Database migration failed: {0}")]
    Migrate(#[source] sqlx::migrate::MigrateError),
    /// Manager could not reopen the recovery store.
    #[error("Cannot open the recovery store: {0}")]
    Recovery(#[from] recovery::StoreError),
    /// Manager could not open the durable work queue.
    #[error("Cannot open the Manager queue: {0}")]
    Queue(#[from] crate::queue::QueueError),
    /// Manager could not register a shutdown signal.
    #[error("Cannot register the shutdown signal: {0}")]
    Signal(#[source] io::Error),
    /// The configured address could not be bound.
    #[error("Cannot bind the Manager listener: {0}")]
    Bind(#[source] io::Error),
    /// The listener stopped due to an I/O error.
    #[error("The Manager listener failed: {0}")]
    Serve(#[source] io::Error),
    /// Active HTTP or database work did not finish before the shutdown deadline.
    #[error("The Manager shutdown deadline expired.")]
    ShutdownDeadline,
}

/// Load configuration, migrate SQLite, and serve HTTP until shutdown.
///
/// Startup can create storage directories and write migrations to SQLite.
///
/// # Errors
///
/// Returns an error if startup or HTTP service fails, or if the drain deadline expires.
pub async fn serve() -> Result<(), StartupError> {
    let config = Config::load().await?;
    let public_origin = config.public_origin()?;
    let bind_address = config.bind_address();

    #[cfg(unix)]
    let mut terminate = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())
        .map_err(StartupError::Signal)?;

    let database = storage::Database::open(&config.db_path).await?;
    config.validate_key_directory().await?;
    let mut backup_dir = config.db_path.as_os_str().to_owned();
    backup_dir.push(".backups");
    let recovery =
        recovery::SecretStore::open(database.pool().clone(), config.key_dir, backup_dir.into())
            .await?;
    let listener = TcpListener::bind(bind_address)
        .await
        .map_err(StartupError::Bind)?;
    let queue = Arc::new(
        crate::queue::Queue::new(
            database.pool().clone(),
            crate::queue::PollAudit,
            crate::polling::clock,
        )
        .await?,
    );
    let inventory = inventory::Inventory::new(recovery.clone());
    let app = Router::new()
        .route("/healthz", get(health::check))
        .with_state(database.clone())
        .merge(auth::router(
            database.pool().clone(),
            &public_origin,
            recovery::web::router(recovery).merge(crate::audit::router(database.pool().clone())),
            inventory::router(inventory.clone()),
        ));
    let shutdown = async move {
        #[cfg(unix)]
        tokio::select! {
            _ = terminate.recv() => {},
            result = tokio::signal::ctrl_c() => log_signal_error(result),
        }
        #[cfg(not(unix))]
        log_signal_error(tokio::signal::ctrl_c().await);
    };
    let (stop_polling, poll_shutdown) = oneshot::channel();
    let (poll_drained, wait_for_polls) = oneshot::channel();
    let shutdown = async move {
        shutdown.await;
        let _ = stop_polling.send(());
    };
    let polling = async {
        crate::polling::run(queue, inventory.clone(), poll_shutdown).await;
        let _ = poll_drained.send(());
    };
    let server = serve_until_shutdown(
        listener,
        app,
        shutdown,
        async {
            let _ = wait_for_polls.await;
            drain(database.pool(), &inventory).await;
        },
        HTTP_DRAIN_TIMEOUT,
    );
    tokio::join!(server, polling).0
}

async fn serve_until_shutdown(
    listener: TcpListener,
    app: Router,
    shutdown: impl Future<Output = ()>,
    drain_services: impl Future<Output = ()>,
    drain_timeout: Duration,
) -> Result<(), StartupError> {
    let (start_drain, drain_requested) = oneshot::channel();
    let server = axum::serve(
        listener,
        app.into_make_service_with_connect_info::<SocketAddr>(),
    )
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
            timeout_at(deadline, async {
                server.await?;
                drain_services.await;
                Ok(())
            })
                .await
                .map_err(|_| StartupError::ShutdownDeadline)?
                .map_err(StartupError::Serve)
        }
    }
}

async fn drain(database: &sqlx::SqlitePool, inventory: &inventory::Inventory) {
    tokio::join!(database.close(), inventory.drain_subscribers());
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
            std::future::ready(()),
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
