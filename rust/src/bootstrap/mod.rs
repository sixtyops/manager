use std::{
    collections::HashMap,
    future::Future,
    io,
    net::{IpAddr, SocketAddr},
    sync::{Arc, Weak},
    time::Duration,
};

use axum::{Router, routing::get};
use thiserror::Error;
use tokio::{
    net::{TcpListener, TcpStream},
    sync::{OwnedSemaphorePermit, RwLock, Semaphore, oneshot, watch},
    task::JoinSet,
    time::{Instant, sleep, timeout_at},
};

use crate::{ConfigError, arming, auth, config::Config, health, recovery, snapshots};

mod http;
#[path = "../inventory/mod.rs"]
pub(crate) mod inventory;
#[path = "../polling/mod.rs"]
pub(crate) mod polling;
pub(crate) mod storage;
pub(crate) mod write_gate;

const MAX_HTTP_CONNECTIONS: usize = 256;
const MAX_HTTP_CONNECTIONS_PER_IP: usize = MAX_HTTP_CONNECTIONS / 4;
const MAX_HTTP_CONNECTIONS_LOOPBACK: usize = MAX_HTTP_CONNECTIONS / 2;
pub(crate) const HTTP_DRAIN_TIMEOUT: Duration = Duration::from_secs(5);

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
    /// Manager could not open the configuration queue.
    #[error("Cannot open the configuration queue: {0}")]
    Queue(#[from] crate::queue::QueueError),
    /// Manager could not initialize preview proof authentication.
    #[error("Cannot initialize configuration approval.")]
    Approval,
    /// The config worker was enabled before a production executor is available.
    #[error("The configuration worker is enabled, but no production executor is installed.")]
    ConfigWorkerUnavailable,
    /// Manager could not reopen the recovery store.
    #[error("Cannot open the recovery store: {0}")]
    Recovery(#[from] recovery::StoreError),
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
    /// The scheduled firmware worker was enabled without a valid external alert target.
    #[error(
        "The scheduled firmware worker requires a valid MANAGER_AUDIT_SYSLOG_ADDR external alert target."
    )]
    FirmwareWorkerAlertTargetRequired,
}

fn validate_firmware_worker_alert_target(
    firmware_worker_enabled: bool,
    has_valid_syslog_target: bool,
) -> Result<(), StartupError> {
    if firmware_worker_enabled && !has_valid_syslog_target {
        Err(StartupError::FirmwareWorkerAlertTargetRequired)
    } else {
        Ok(())
    }
}

/// Load configuration, migrate SQLite, and serve HTTP until shutdown.
///
/// Startup can create storage directories and write migrations to SQLite.
///
/// # Errors
///
/// Returns an error if startup or HTTP service fails, or if the drain deadline expires.
pub async fn serve() -> Result<(), StartupError> {
    serve_with_backup_clock(|| jiff::Timestamp::now().as_millisecond()).await
}

#[doc(hidden)]
#[expect(
    clippy::too_many_lines,
    reason = "Keep the service startup lifecycle and its joined tasks together"
)]
pub async fn serve_with_backup_clock(
    backup_utc_ms: impl Fn() -> i64 + Send + Sync + 'static,
) -> Result<(), StartupError> {
    let config = Config::load().await?;
    if config.allow_dev_bench_key {
        tracing::warn!(
            "Dev bench key mode is enabled. Use this mode only on the dedicated dev lab."
        );
    }
    let public_origin = config.public_origin()?;
    let attestation_roots = config
        .arming_attestation_roots_pem
        .as_deref()
        .map(crate::arming::load_roots)
        .transpose()
        .map_err(|()| ConfigError::AttestationRoots)?
        .unwrap_or_default();
    let bind_address = config.bind_address();

    #[cfg(unix)]
    let mut terminate = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())
        .map_err(StartupError::Signal)?;

    let database = storage::Database::open(&config.db_path).await?;
    config.validate_key_directory().await?;
    if !config.allow_dev_bench_key {
        arming::enforce_hardware_key_policy(database.pool())
            .await
            .map_err(StartupError::Connect)?;
    }
    let mut backup_dir = config.db_path.as_os_str().to_owned();
    backup_dir.push(".backups");
    let recovery =
        recovery::SecretStore::open(database.pool().clone(), config.key_dir, backup_dir.into())
            .await?;
    let admission = crate::admission::Service::open(database.pool()).await?;
    let syslog = match std::env::var("MANAGER_AUDIT_SYSLOG_ADDR")
        .ok()
        .map(|addr| auth::syslog::SyslogTarget::parse(&addr))
    {
        Some(Ok(target)) => Some((
            target,
            auth::syslog::cursor(database.pool())
                .await
                .map_err(StartupError::Connect)?,
        )),
        Some(Err(_)) => {
            tracing::warn!("invalid MANAGER_AUDIT_SYSLOG_ADDR; audit forwarding disabled");
            None
        }
        None => None,
    };
    validate_firmware_worker_alert_target(config.firmware_worker_enabled, syslog.is_some())?;
    crate::firmware::leases::reconcile(database.pool())
        .await
        .map_err(StartupError::Connect)?;
    let queue_pool = admission.pool().clone();
    let config_executor = crate::config_jobs::tachyon_executor::TachyonExecutor::new(
        queue_pool.clone(),
        Arc::clone(admission.queue()),
        recovery.clone(),
    );
    let config_worker = crate::config_jobs::worker::Worker::production(Arc::new(config_executor));
    if config.worker_enabled && !config_worker.is_available() {
        return Err(StartupError::ConfigWorkerUnavailable);
    }
    let config_run = crate::config_jobs::worker::admin_router(
        config_worker.clone(),
        queue_pool.clone(),
        Arc::clone(admission.queue()),
    );
    let config_preview = crate::config_preview::approval::Service::new(recovery.clone())
        .map_err(|_| StartupError::Approval)?;
    let poll_queue = Arc::clone(admission.queue());
    let backups = snapshots::backup_api::Backups::new(
        recovery.clone(),
        Arc::clone(admission.queue()),
        backup_utc_ms,
    );
    let firmware = crate::firmware::Store::open(recovery.clone(), &config.db_path)
        .await?
        .with_dev_firmware_bench(config.allow_dev_bench_key);
    let firmware_worker_store = firmware.clone();
    let cleanup = firmware.cleanup.clone();
    let listener = TcpListener::bind(bind_address)
        .await
        .map_err(StartupError::Bind)?;
    let mut inventory = inventory::Inventory::new(recovery.clone(), admission.job_revision.clone());
    inventory.manager_bind_ip = Some(bind_address.ip());
    let gate = std::sync::Arc::new(RwLock::new(()));
    let app = Router::new()
        .route("/healthz", get(health::check))
        .with_state(database.clone())
        .merge(auth::router(
            database.pool().clone(),
            &public_origin,
            config.allow_dev_bench_key,
            recovery::web::router(recovery.clone())
                .merge(crate::config_preview::router(
                    config_preview,
                    admission.clone(),
                ))
                .merge(config_run)
                .merge(crate::audit::router(database.pool().clone()))
                .merge(crate::admission::failure_hold_router(queue_pool.clone()))
                .merge(crate::stop::write_router(queue_pool.clone()))
                .merge(crate::firmware::router(firmware.clone()))
                .merge(arming::admin_router(
                    database.pool().clone(),
                    &public_origin,
                    attestation_roots,
                    config.allow_dev_bench_key,
                ))
                .merge(snapshots::backup_api::pin_router(inventory.clone())),
            inventory::router(inventory.clone())
                .merge(crate::auth::standards::drift::router(recovery.clone()))
                .merge(crate::stop::read_router(queue_pool.clone()))
                .merge(crate::executor::router(queue_pool.clone()))
                .merge(snapshots::backup_api::router(backups.clone()))
                .merge(crate::admission::router(admission))
                .merge(arming::operator_router(
                    database.pool().clone(),
                    config.allow_dev_bench_key,
                ))
                .merge(crate::firmware::upload_router(firmware.clone()))
                .merge(crate::firmware::weather_router(&firmware))
                .merge(snapshots::web::router(recovery)),
        ));
    let app = app.layer(axum::middleware::from_fn_with_state(
        gate.clone(),
        write_gate::admit,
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
    let (stop_syslog, syslog_stop) = watch::channel(false);
    let (syslog_done, syslog_drained) = oneshot::channel();
    let syslog_task = syslog.map(|(target, cursor)| {
        auth::syslog::start_audit_syslog_forwarder(
            database.pool().clone(),
            target,
            syslog_stop,
            cursor,
        )
    });
    let syslog_join = async {
        if let Some(task) = syslog_task
            && let Err(error) = task.await
        {
            tracing::error!(%error, "audit_syslog.task_failed");
        }
        let _ = syslog_done.send(());
    };
    let (stop_poll, poll_stop) = watch::channel(false);
    let firmware_stop = poll_stop.clone();
    let (stop_config_worker, config_worker_stop) = watch::channel(false);
    let (stop_firmware_worker, firmware_worker_stop) = watch::channel(false);
    let (poll_done, poll_drained) = oneshot::channel();
    let (firmware_done, firmware_drained) = oneshot::channel();
    let worker = async {
        polling::run(
            Arc::clone(&poll_queue),
            inventory.clone(),
            gate.clone(),
            poll_stop,
        )
        .await;
        let _ = poll_done.send(());
    };
    let config_worker_task = if config.worker_enabled {
        let config_worker = config_worker.clone();
        let pool = database.pool().clone();
        let queue = Arc::clone(&poll_queue);
        crate::config_jobs::worker::spawn(true, config_worker, pool, queue, config_worker_stop)
    } else {
        None
    };
    let config_worker_join = async {
        if let Some(task) = config_worker_task
            && let Err(error) = task.await
        {
            tracing::error!(%error, "config_worker.task_failed");
        }
    };
    let firmware_worker_task = crate::firmware::spawn_rollout_worker(
        config.firmware_worker_enabled,
        firmware_worker_store,
        firmware_worker_stop,
    );
    let firmware_worker_join = async move {
        if let Some(task) = firmware_worker_task
            && let Err(error) = task.await
        {
            tracing::error!(%error, "firmware_rollout_worker.task_failed");
        }
        let _ = firmware_done.send(());
    };
    let http = async {
        let result = serve_until_shutdown(
            listener,
            app,
            async {
                shutdown.await;
                backups.stop_admission(Instant::now());
                stop_syslog.send_replace(true);
                stop_poll.send_replace(true);
                stop_config_worker.send_replace(true);
                stop_firmware_worker.send_replace(true);
            },
            async {
                let _ = poll_drained.await;
                let _ = firmware_drained.await;
                let _ = syslog_drained.await;
                cleanup.drain().await;
                drain(database.pool(), &queue_pool, &inventory, &backups, &gate).await;
            },
            HTTP_DRAIN_TIMEOUT,
        )
        .await;
        backups.stop_admission(Instant::now());
        stop_syslog.send_replace(true);
        stop_poll.send_replace(true);
        stop_config_worker.send_replace(true);
        stop_firmware_worker.send_replace(true);
        result
    };
    tokio::join!(
        http,
        worker,
        backups.run_schedule(gate.clone()),
        config_worker_join,
        firmware.sync_releases(gate.clone(), firmware_stop),
        firmware_worker_join,
        syslog_join
    )
    .0
}

pub(crate) async fn serve_until_shutdown(
    listener: TcpListener,
    app: Router,
    shutdown: impl Future<Output = ()>,
    drain_services: impl Future<Output = ()>,
    drain_timeout: Duration,
) -> Result<(), StartupError> {
    let (start_drain, _) = watch::channel(false);
    let slots = Arc::new(Semaphore::new(MAX_HTTP_CONNECTIONS));
    let mut peers = HashMap::new();
    let mut connections = JoinSet::new();
    tokio::pin!(shutdown);

    'server: loop {
        let accept = accept_connection(|| listener.accept());
        tokio::pin!(accept);
        let (stream, peer) = loop {
            tokio::select! {
                biased;
                () = &mut shutdown => break 'server,
                result = connections.join_next(), if !connections.is_empty() => {
                    log_http_task(result);
                }
                connection = &mut accept => break connection,
            }
        };
        let Ok(permit) = Arc::clone(&slots).try_acquire_owned() else {
            tracing::warn!(%peer, limit = MAX_HTTP_CONNECTIONS, "http.global_connection_limit");
            continue;
        };
        let Some(peer_permit) = peer_slot(&mut peers, peer.ip().to_canonical()) else {
            tracing::warn!(%peer, "http.peer_connection_limit");
            continue;
        };
        connections.spawn(http::serve_connection(
            stream,
            permit,
            peer_permit,
            app.clone(),
            peer,
            start_drain.subscribe(),
        ));
    }

    drop(listener);
    start_drain.send_replace(true);
    timeout_at(Instant::now() + drain_timeout, async {
        while let Some(result) = connections.join_next().await {
            log_http_task(Some(result));
        }
        drain_services.await;
    })
    .await
    .map_err(|_| StartupError::ShutdownDeadline)
}

async fn accept_connection<F: Future<Output = io::Result<(TcpStream, SocketAddr)>>>(
    mut accept: impl FnMut() -> F,
) -> (TcpStream, SocketAddr) {
    loop {
        match accept().await {
            Ok(connection) => return connection,
            Err(error) => {
                tracing::warn!(%error, "http.accept_failed");
                // Connection-level errors can be retried immediately. Other errors may persist.
                if !matches!(
                    error.kind(),
                    io::ErrorKind::ConnectionAborted
                        | io::ErrorKind::ConnectionReset
                        | io::ErrorKind::Interrupted
                ) {
                    sleep(Duration::from_secs(1)).await;
                }
            }
        }
    }
}

fn peer_slot(
    peers: &mut HashMap<IpAddr, Weak<Semaphore>>,
    ip: IpAddr,
) -> Option<OwnedSemaphorePermit> {
    peers.retain(|_, slots| slots.strong_count() > 0);
    let slots = peers.get(&ip).and_then(Weak::upgrade).unwrap_or_else(|| {
        let limit = if ip.is_loopback() {
            MAX_HTTP_CONNECTIONS_LOOPBACK
        } else {
            MAX_HTTP_CONNECTIONS_PER_IP
        };
        let slots = Arc::new(Semaphore::new(limit));
        peers.insert(ip, Arc::downgrade(&slots));
        slots
    });
    slots.try_acquire_owned().ok()
}

fn log_http_task(result: Option<Result<(), tokio::task::JoinError>>) {
    if let Some(Err(error)) = result {
        tracing::error!(%error, "http.connection_task_failed");
    }
}

pub(crate) async fn drain(
    database: &sqlx::SqlitePool,
    queue_pool: &sqlx::SqlitePool,
    inventory: &inventory::Inventory,
    backups: &snapshots::backup_api::Backups,
    gate: &RwLock<()>,
) {
    let close_database = async {
        let _drained = gate.write().await;
        backups.drain().await;
        tokio::join!(database.close(), queue_pool.close());
    };
    tokio::join!(close_database, inventory.drain_subscribers());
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
    async fn accept_retries_connection_errors_and_resource_exhaustion() -> io::Result<()> {
        let listener = TcpListener::bind("127.0.0.1:0").await?;
        let client = TcpStream::connect(listener.local_addr()?).await?;
        let mut errors = [
            io::ErrorKind::ConnectionAborted.into(),
            io::Error::from_raw_os_error(rustix::io::Errno::MFILE.raw_os_error()),
            io::Error::from_raw_os_error(rustix::io::Errno::NFILE.raw_os_error()),
        ]
        .into_iter();
        let start = Instant::now();
        let (_, peer) = timeout(
            Duration::from_secs(5),
            accept_connection(|| {
                let error = errors.next();
                let listener = &listener;
                async move {
                    if let Some(error) = error {
                        Err(error)
                    } else {
                        listener.accept().await
                    }
                }
            }),
        )
        .await?;
        assert_eq!(peer, client.local_addr()?);
        assert!(start.elapsed() >= Duration::from_secs(2));
        Ok(())
    }

    #[test]
    fn peer_slots_are_bounded_and_released() {
        let mut peers = HashMap::new();
        let ip = IpAddr::from([192, 0, 2, 1]);
        let mut permits = (0..MAX_HTTP_CONNECTIONS_PER_IP)
            .map(|_| peer_slot(&mut peers, ip).unwrap())
            .collect::<Vec<_>>();
        assert!(peer_slot(&mut peers, ip).is_none());
        assert!(peer_slot(&mut peers, IpAddr::from([192, 0, 2, 2])).is_some());
        permits.pop();
        assert!(peer_slot(&mut peers, ip).is_some());
        drop(permits);
        assert!(peer_slot(&mut peers, ip).is_some());
        assert_eq!(peers.len(), 1);
    }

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

    #[test]
    fn firmware_worker_without_syslog_target_fails_closed() {
        let result = validate_firmware_worker_alert_target(true, false);
        assert!(matches!(
            result,
            Err(StartupError::FirmwareWorkerAlertTargetRequired)
        ));
    }

    #[test]
    fn firmware_worker_disabled_needs_no_syslog_target() {
        assert!(validate_firmware_worker_alert_target(false, false).is_ok());
    }

    #[test]
    fn firmware_worker_with_syslog_target_starts() {
        assert!(validate_firmware_worker_alert_target(true, true).is_ok());
    }
}
