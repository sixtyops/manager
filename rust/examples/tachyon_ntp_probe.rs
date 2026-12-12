//! Run one Tachyon NTP write against an acceptance workspace and a loopback fake.

include!("ntp_support/modules.rs");

pub mod tachyon {
    pub use super::tachyon_reader::{NTP_SERVER, poll, read_config};
    pub(crate) mod write {
        pub(crate) use super::super::tachyon_reader::write::{
            SafeFields, prepare_config, prepare_ntp, read_ntp_document,
        };
    }

    pub(crate) fn ntp_evidence(
        model: &str,
        released: Option<&'static str>,
    ) -> Option<&'static str> {
        super::tachyon_reader::ntp_evidence(model, released)
            .or((model == "TNA-301").then_some(super::FIRMWARE))
            .or((model == "TNA-303L-65").then_some("1.15.1-rev-8541"))
    }

    pub(crate) fn ntp_port_allowed(address: std::net::SocketAddr) -> bool {
        address.ip().is_loopback() || super::tachyon_reader::ntp_port_allowed(address)
    }
}

use std::{
    io,
    net::SocketAddr,
    path::{Path, PathBuf},
    time::Duration,
};

use serde::Deserialize;
use serde_json::{Value, json};
use sqlx::sqlite::{SqliteConnectOptions, SqlitePoolOptions};
use zeroize::Zeroizing;

use read_contract::{Credential, ExpectedIdentity, Fingerprint, Role, Target};
use session::{Session, clock, deadline, schedule};

const FIRMWARE: &str = "acceptance-ntp-1";
type ProbeError = Box<dyn std::error::Error + Send + Sync>;

#[derive(Deserialize)]
struct Input {
    database: PathBuf,
    site_id: i64,
    target_id: i64,
    #[serde(default = "default_model")]
    model: String,
    job_id: Option<i64>,
    serial: Option<String>,
    #[serde(default)]
    cookie: Zeroizing<String>,
    origin: Option<String>,
    freshness_deadline_ms: Option<i64>,
    fake: SocketAddr,
    pin: Fingerprint,
    start_hour: i8,
    end_hour: i8,
    username: String,
    password: Zeroizing<String>,
}

fn default_model() -> String {
    "TNA-301".into()
}

#[tokio::main(flavor = "current_thread")]
async fn main() -> Result<(), ProbeError> {
    let args = std::env::args().skip(1).collect::<Vec<_>>();
    if args.first().map(String::as_str) == Some("--serve") {
        return serve_probe(
            args.iter().any(|arg| arg == "--recover"),
            args.iter().any(|arg| arg == "--poll"),
        )
        .await;
    }
    let Ok(input) = serde_json::from_reader(io::stdin().lock()) else {
        return Err(io::Error::other("invalid_acceptance_tachyon_ntp_clock_input").into());
    };
    println!("{}", step(input).await?);
    Ok(())
}

async fn serve_probe(recover: bool, poll: bool) -> Result<(), ProbeError> {
    let config = config::Config::load().await?;
    let bind = config.bind_address();
    if !bind.ip().is_loopback() {
        return Err(io::Error::other("The probe HTTP server requires loopback").into());
    }
    let directory =
        tokio::fs::canonicalize(config.db_path.parent().ok_or_else(|| {
            io::Error::other("The probe requires an acceptance database directory")
        })?)
        .await?;
    workspace(&directory.join("manager.db"))?;
    let database = bootstrap::storage::Database::open(&config.db_path).await?;
    config.validate_key_directory().await?;
    let origin = config.public_origin()?;
    let mut backups = config.db_path.into_os_string();
    backups.push(".backups");
    let store =
        recovery::SecretStore::open(database.pool().clone(), config.key_dir, backups.into())
            .await?;
    let roots = match config.arming_attestation_roots_pem.as_deref() {
        Some(path) => arming::load_roots(path)
            .map_err(|()| io::Error::other("Invalid MANAGER_ARMING_ATTESTATION_ROOTS_PEM"))?,
        None => Vec::new(),
    };
    let session = Session::open(
        database.pool(),
        store,
        Zeroizing::new(String::new()),
        &origin,
        roots,
    )
    .await?;
    let config_executor = config_jobs::tachyon_executor::TachyonExecutor::new(
        database.pool().clone(),
        std::sync::Arc::clone(&session.queue),
        session.store.clone(),
    );
    let config_worker =
        config_jobs::worker::Worker::production(std::sync::Arc::new(config_executor));
    let (stop_config_worker, config_worker_stop) = tokio::sync::watch::channel(false);
    let config_worker_task = config_jobs::worker::spawn(
        recover,
        config_worker,
        database.pool().clone(),
        std::sync::Arc::clone(&session.queue),
        config_worker_stop,
    );
    let poll_gate = std::sync::Arc::clone(&session.gate);
    let (stop_polling, poll_stop) = tokio::sync::watch::channel(false);
    let poll_task = poll.then(|| {
        let queue = std::sync::Arc::clone(&session.queue);
        let inventory = session.inventory.clone();
        let gate = std::sync::Arc::clone(&poll_gate);
        tokio::spawn(async move {
            bootstrap::polling::run(queue, inventory, gate, poll_stop).await;
        })
    });
    let listener = tokio::net::TcpListener::bind(bind).await?;
    let app = session.app.clone().merge(
        axum::Router::new()
            .route("/healthz", axum::routing::get(health::check))
            .with_state(database),
    );
    let mut terminate = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())?;
    axum::serve(
        listener,
        app.into_make_service_with_connect_info::<SocketAddr>(),
    )
    .with_graceful_shutdown(async move {
        terminate.recv().await;
    })
    .await?;
    stop_polling.send_replace(true);
    if let Some(task) = poll_task {
        task.await.map_err(io::Error::other)?;
    }
    stop_config_worker.send_replace(true);
    if let Some(task) = config_worker_task {
        task.await.map_err(io::Error::other)?;
    }
    Ok(())
}

fn workspace(database: &Path) -> Result<&Path, ProbeError> {
    database
        .parent()
        .filter(|dir| dir.ends_with("data"))
        .and_then(Path::parent)
        .filter(|dir| {
            dir.file_name()
                .is_some_and(|name| name.to_string_lossy().starts_with("manager-acceptance-"))
        })
        .filter(|dir| {
            ["/tmp", "/var/tmp"].iter().any(|root| {
                std::fs::canonicalize(root).is_ok_and(|root| dir.parent() == Some(root.as_path()))
            })
        })
        .ok_or_else(|| io::Error::other("The probe requires an acceptance workspace").into())
}

async fn step(input: Input) -> Result<Value, ProbeError> {
    if !input.fake.ip().is_loopback() {
        return Err(io::Error::other("The device must use a loopback address").into());
    }
    let database = tokio::fs::canonicalize(&input.database).await?;
    let keys = workspace(&database)?.join("keys");
    let pool = SqlitePoolOptions::new()
        .max_connections(1)
        .connect_with(
            SqliteConnectOptions::new()
                .filename(&database)
                .foreign_keys(true)
                .busy_timeout(Duration::from_secs(5)),
        )
        .await?;
    let mut backups = database.into_os_string();
    backups.push(".backups");
    let store = recovery::SecretStore::open(pool.clone(), keys, backups.into()).await?;
    let roots = match std::env::var("MANAGER_ARMING_ATTESTATION_ROOTS_PEM").ok() {
        Some(path) => arming::load_roots(&path)
            .map_err(|()| io::Error::other("Invalid MANAGER_ARMING_ATTESTATION_ROOTS_PEM"))?,
        None => Vec::new(),
    };
    let session = Session::open(
        &pool,
        store,
        input.cookie,
        &url::Url::parse(input.origin.as_deref().unwrap_or("http://127.0.0.1"))?,
        roots,
    )
    .await?;
    let identity = ExpectedIdentity {
        model: input.model.clone(),
        role: Role::Ap,
        verified_serial: input.serial,
    };
    let target = Target {
        address: input.fake,
        approved_pin: Some(input.pin),
        expected: &identity,
        deadline: deadline(),
    };
    let credential = Credential {
        username: &input.username,
        password: &input.password,
    };
    let Some(job) = input.job_id else {
        let (observed, at) = session
            .observe((input.target_id, input.site_id), &target, &credential)
            .await?;
        return Ok(
            json!({"state": "observed", "serial": observed.serial, "observed_at": at.as_second()}),
        );
    };
    let reads = std::cell::Cell::new(0);
    let dispatch_clock = || {
        let mut now = clock();
        if let Some(freshness) = input.freshness_deadline_ms {
            let read = reads.get();
            reads.set(read + 1);
            now.utc_ms = if read < 2 { freshness - 1 } else { freshness };
        }
        now
    };
    let result = session
        .dispatch(
            (input.site_id, input.target_id, job),
            &schedule(input.start_hour, input.end_hour),
            &target,
            &credential,
            FIRMWARE,
            "time.new.example",
            dispatch_clock,
            |_| {},
            |_, _| {},
            |_, _, _| true,
        )
        .await;
    match result {
        Ok(verified) => Ok(json!({"verified": verified})),
        Err(error)
            if input.freshness_deadline_ms.is_some()
                && matches!(
                    error.downcast_ref::<queue::QueueError>(),
                    Some(queue::QueueError::TransitionRejected)
                ) =>
        {
            Ok(json!({"verified": false}))
        }
        Err(error) => Err(error),
    }
}
