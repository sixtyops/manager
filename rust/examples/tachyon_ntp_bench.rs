//! Run the NTP round trip on an owner-reserved Manager-dev AP.
//!
//! From rust/, run `cargo run --locked --example tachyon_ntp_bench` and supply
//! one line on stdin with the path to a private JSON file (mode 0600).
//! The file contains `run_name`, `access_file` (an absolute path to the owner's
//! mode-0600 file with AP IP, AP serial, and AP owner reservation fields),
//! `workspace` (a new absolute directory for Manager state and audit),
//! `address` (the reserved AP socket on port 443), `pin` (32 SHA-256 bytes),
//! `model`, `firmware`, `serial`, `username`, `password`, `manager_password`
//! (for the isolated Manager workspace), `server`
//! (the temporary NTP server), and `start_hour` and `end_hour` (UTC bench window).
//! To recover after an interruption, run the example with `-- --resume`
//! and supply the same input file during an approved window.
//! After you confirm the AP has no pending config work, use
//! `-- --release-no-effect` with the same input file. The command checks the
//! lease fence and full baseline before it records the release.
//! If that file is lost, use `-- --recover-to <server>` with a new input file,
//! a new workspace and Manager password, and `server` set to the same value.
//! Keep the new input file so `--resume` can verify an interrupted recovery.

include!("ntp_support/modules.rs");

#[path = "ntp_support/arming.rs"]
mod test_arming;

#[path = "ntp_support/reservation.rs"]
mod reservation;

pub mod tachyon {
    pub use super::tachyon_reader::{NTP_SERVER, poll, read_config};
    pub(crate) mod write {
        pub(crate) use super::super::tachyon_reader::write::{
            SafeFields, prepare_config, prepare_ntp, read_ntp_document,
        };
    }
    pub(crate) use write::read_ntp_document;

    pub(crate) fn ntp_port_allowed(address: std::net::SocketAddr) -> bool {
        address.ip().is_loopback() || super::tachyon_reader::ntp_port_allowed(address)
    }

    pub(crate) fn ntp_evidence(
        model: &str,
        released: Option<&'static str>,
    ) -> Option<&'static str> {
        super::BENCH_EVIDENCE
            .get()
            .filter(|(approved_model, _)| *approved_model == model)
            .map(|(_, firmware)| firmware.as_str())
            .or(super::tachyon_reader::ntp_evidence(model, released))
    }
}

use std::os::unix::fs::{DirBuilderExt, MetadataExt, PermissionsExt};
use std::{
    cell::Cell,
    fs::{self, File},
    io,
    net::SocketAddr,
    path::{Path, PathBuf},
    sync::OnceLock,
    time::Duration,
};

use axum::http::{Method, header};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use zeroize::Zeroizing;

use read_contract::{Credential, ExpectedIdentity, Fingerprint, ReadError, Role, Target};
use session::{
    DISPATCH_LEASE_MS, DispatchStep, Error, IO_BUDGET, RequestStatus, Session, clock, deadline,
    schedule,
};

static BENCH_EVIDENCE: OnceLock<(String, String)> = OnceLock::new();

#[derive(Clone, Copy)]
enum Step {
    None,
    InputRead,
    ReservationVerified,
    SavedPlanLoaded,
    SessionOpened,
    DeviceRegistered,
    IdentityVerified,
    BaselineRead,
    JobApproved,
    PlanSaved,
    Dispatch(DispatchStep),
    PreflightPassed,
    WriteVerified,
    AttemptReconciled,
    RestoreJobApproved,
    RestorePlanSaved,
    RestoreWriteVerified,
}

impl Step {
    fn name(self) -> &'static str {
        match self {
            Self::None => "none",
            Self::InputRead => "input read",
            Self::ReservationVerified => "reservation verified",
            Self::SavedPlanLoaded => "saved plan loaded",
            Self::SessionOpened => "Manager session opened",
            Self::DeviceRegistered => "site and device registered",
            Self::IdentityVerified => "AP identity verified",
            Self::BaselineRead => "baseline read",
            Self::JobApproved => "write job approved",
            Self::PlanSaved => "write plan saved",
            Self::Dispatch(DispatchStep::LeaseClaimed) => "dispatch lease claimed",
            Self::Dispatch(DispatchStep::ContextLoaded) => "dispatch context loaded",
            Self::PreflightPassed => "bench preflight passed",
            Self::WriteVerified => "write verified",
            Self::AttemptReconciled => "attempt reconciled",
            Self::RestoreJobApproved => "restore job approved",
            Self::RestorePlanSaved => "restore plan saved",
            Self::RestoreWriteVerified => "restore write verified",
        }
    }
}

#[derive(Debug, thiserror::Error)]
enum BenchError {
    #[error("invalid arguments")]
    Arguments,
    #[error("reservation check failed")]
    Reservation,
    #[error("maintenance window has insufficient time")]
    Window,
    #[error("dry run failed")]
    DryRun,
    #[error("the AP returned an error document")]
    ConfigErrorResponse,
    #[error("the export has no NTP server list")]
    NtpServersMissing,
    #[error("the NTP server list is not an array")]
    NtpServersNotArray,
    #[error("the NTP server list is empty")]
    NtpServersEmpty,
    #[error("the first NTP server is not a string")]
    NtpServerNotString,
    #[error("the first NTP server is blank")]
    NtpServerBlank,
    #[error("choose a temporary NTP server that differs from the first server")]
    NtpServerUnchanged,
    #[error("Manager classified the NTP change as ineligible")]
    PreviewHeld,
    #[error("config document changed")]
    DocumentChanged,
    #[error("dispatch lease has insufficient time")]
    LeaseBudget,
    #[error("write readback unconfirmed")]
    Readback,
    #[error("The saved job has no open attempt")]
    NoOpenAttempt,
    #[error("{0}")]
    Release(String),
}

struct Progress {
    completed: Cell<Step>,
    operation: Cell<&'static str>,
    device_error: Cell<Option<ReadError>>,
    resume_available: Cell<bool>,
}

impl Progress {
    fn new() -> Self {
        Self {
            completed: Cell::new(Step::None),
            operation: Cell::new("read input"),
            device_error: Cell::new(None),
            resume_available: Cell::new(false),
        }
    }

    fn set(&self, step: Step) {
        self.completed.set(step);
        if matches!(step, Step::PlanSaved | Step::SavedPlanLoaded) {
            self.resume_available.set(true);
        }
    }

    fn start(&self, name: &'static str) {
        self.operation.set(name);
        self.device_error.set(None);
    }

    fn failure_message(&self, error: &(dyn std::error::Error + 'static)) -> String {
        let operation = self.operation.get();
        let step = self.completed.get().name();
        let kind = self
            .device_error
            .take()
            .map_or_else(|| error_kind(error), |error| format!("{error:?}"));
        format!("Bench failed during {operation} ({kind}). Last completed step: {step}.")
    }
}

fn error_kind(error: &(dyn std::error::Error + 'static)) -> String {
    use queue::QueueError;
    use queue::windows::WindowError;
    use recovery::StoreError;

    if let Some(error) = error.downcast_ref::<BenchError>() {
        return match error {
            BenchError::Release(message) => message.clone(),
            _ => format!("{error:?}: {error}"),
        };
    }
    if let Some(error) = error.downcast_ref::<ReadError>() {
        return format!("{error:?}");
    }
    if let Some(error) = error.downcast_ref::<RequestStatus>() {
        return format!("HTTP {}", error.0.as_u16());
    }
    if let Some(error) = error.downcast_ref::<io::Error>() {
        return format!("{:?}", error.kind());
    }
    if let Some(error) = error.downcast_ref::<tempfile::PersistError>() {
        return format!("{:?}", error.error.kind());
    }
    if let Some(error) = error.downcast_ref::<serde_json::Error>() {
        return error.io_error_kind().map_or_else(
            || format!("JSON::{:?}", error.classify()),
            |kind| format!("{kind:?}"),
        );
    }
    let kind = if let Some(error) = error.downcast_ref::<QueueError>() {
        match error {
            QueueError::AlreadyOpen => "Queue::AlreadyOpen",
            QueueError::DataDirectoryLock(_) => "Queue::DataDirectoryLock",
            QueueError::MissingDeadline => "Queue::MissingDeadline",
            QueueError::Full => "Queue::Full",
            QueueError::AdmissionRequired => "Queue::AdmissionRequired",
            QueueError::HardwareArmingRequired => "Queue::HardwareArmingRequired",
            QueueError::InvalidLease => "Queue::InvalidLease",
            QueueError::TransitionRejected => "Queue::TransitionRejected",
            QueueError::Window(_) => "Queue::Window",
            QueueError::Storage(_) => "Queue::Storage",
            QueueError::Commit(_) => "Queue::Commit",
        }
    } else if let Some(error) = error.downcast_ref::<StoreError>() {
        match error {
            StoreError::Unverified => "Store::Unverified",
            StoreError::AlreadyConfigured => "Store::AlreadyConfigured",
            StoreError::Authentication => "Store::Authentication",
            StoreError::InvalidDirectory => "Store::InvalidDirectory",
            StoreError::Unavailable => "Store::Unavailable",
            StoreError::InvalidOperation => "Store::InvalidOperation",
            StoreError::File(_) => "Store::File",
            StoreError::FileTask(_) => "Store::FileTask",
            StoreError::Database(_) => "Store::Database",
        }
    } else if let Some(error) = error.downcast_ref::<WindowError>() {
        match error {
            WindowError::InvalidSettings => "Window::InvalidSettings",
            WindowError::DateRange => "Window::DateRange",
        }
    } else if error.is::<sqlx::Error>() {
        "DatabaseError"
    } else {
        "UnexpectedError"
    };
    kind.to_owned()
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Input {
    run_name: String,
    access_file: PathBuf,
    workspace: PathBuf,
    address: SocketAddr,
    pin: Fingerprint,
    model: String,
    firmware: String,
    serial: String,
    username: Zeroizing<String>,
    password: Zeroizing<String>,
    manager_password: Zeroizing<String>,
    server: String,
    start_hour: i8,
    end_hour: i8,
}

fn input(path: &Path) -> Result<Input, Error> {
    let file = File::open(path)?;
    let metadata = file.metadata()?;
    if !metadata.is_file()
        || metadata.uid() != rustix::process::geteuid().as_raw()
        || metadata.permissions().mode() & 0o7777 != 0o600
    {
        return Err(io::Error::other("Use a private bench input file with mode 0600").into());
    }
    let input: Input = serde_json::from_reader(io::BufReader::new(file))?;
    let name = input.run_name.as_bytes();
    let valid_name = name.len() <= 80
        && name.first().is_some_and(u8::is_ascii_alphanumeric)
        && name
            .iter()
            .all(|c| c.is_ascii_alphanumeric() || b"._-".contains(c));
    if !valid_name
        || !input.workspace.is_absolute()
        || !tachyon::ntp_port_allowed(input.address)
        || !matches!(input.model.as_str(), "TNA-301" | "TNA-303X")
        || [&input.firmware, &input.serial, &input.server]
            .iter()
            .any(|value| value.trim().is_empty())
    {
        return Err(io::Error::other(
            "The bench requires a named owner reservation and an exact AP identity",
        )
        .into());
    }
    Ok(input)
}

#[tokio::main(flavor = "current_thread")]
async fn main() -> std::process::ExitCode {
    let step = Progress::new();
    if let Err(error) = run_command(&step).await {
        eprintln!("{}", step.failure_message(error.as_ref()));
        return std::process::ExitCode::FAILURE;
    }
    std::process::ExitCode::SUCCESS
}

#[derive(Clone, Copy)]
enum Command {
    RoundTrip,
    Resume,
    RecoverTo,
    ReleaseNoEffect,
}

async fn run_command(step: &Progress) -> Result<(), Error> {
    let mut path = String::new();
    io::stdin().read_line(&mut path)?;
    let path = std::path::absolute(path.trim_end())?;
    let mut input = input(&path)?;
    step.set(Step::InputRead);
    step.start("parse command arguments");
    let command = match std::env::args().skip(1).collect::<Vec<_>>().as_slice() {
        [] => Command::RoundTrip,
        [arg] if arg == "--resume" => Command::Resume,
        [arg] if arg == "--release-no-effect" => Command::ReleaseNoEffect,
        [arg, server] if arg == "--recover-to" && server == &input.server => Command::RecoverTo,
        _ => return Err(BenchError::Arguments.into()),
    };
    step.start("check owner reservation");
    reservation::check(&input)?;
    step.set(Step::ReservationVerified);
    let result = run(&mut input, command, step).await;
    if result.is_err()
        && step.resume_available.get()
        && !matches!(command, Command::ReleaseNoEffect)
    {
        eprintln!(
            "Resume from rust/ during an approved window. {}",
            resume_command(&path)
        );
    }
    result
}

fn resume_command(path: &Path) -> String {
    let quoted = path.to_string_lossy().replace('\'', "'\"'\"'");
    format!(
        "printf '%s\\n' '{quoted}' | cargo run --locked --example tachyon_ntp_bench -- --resume"
    )
}

async fn open(input: &Input, command: Command) -> Result<Session, Error> {
    let resume = matches!(command, Command::Resume | Command::ReleaseNoEffect);
    if resume {
        let metadata = fs::symlink_metadata(&input.workspace)?;
        if !metadata.is_dir()
            || metadata.uid() != rustix::process::geteuid().as_raw()
            || metadata.permissions().mode() & 0o7777 != 0o700
        {
            return Err(io::Error::other("Use the saved private bench workspace").into());
        }
    } else {
        fs::DirBuilder::new().mode(0o700).create(&input.workspace)?;
    }
    let database =
        bootstrap::storage::Database::open(&input.workspace.join("data/manager.db")).await?;
    let store = recovery::SecretStore::open(
        database.pool().clone(),
        input.workspace.join("keys"),
        input.workspace.join("backups"),
    )
    .await?;
    let roots = if std::env::var("ACCEPTANCE_TARGET").is_ok_and(|target| target == "rust") {
        vec![test_arming::acceptance_root()?]
    } else if let Ok(path) = std::env::var("MANAGER_ARMING_ATTESTATION_ROOTS_PEM") {
        arming::load_roots(&path)
            .map_err(|()| io::Error::other("Invalid MANAGER_ARMING_ATTESTATION_ROOTS_PEM"))?
    } else {
        Vec::new()
    };
    let mut session = Session::open(
        database.pool(),
        store,
        Zeroizing::new(String::new()),
        &url::Url::parse("http://127.0.0.1")?,
        roots,
    )
    .await?;
    if matches!(command, Command::ReleaseNoEffect) {
        return Ok(session);
    }
    let form = |fields: &[(&str, &str)]| {
        url::form_urlencoded::Serializer::new(String::new())
            .extend_pairs(fields)
            .finish()
            .into_bytes()
    };
    if !resume {
        session
            .request(
                Method::POST,
                "/setup",
                "application/x-www-form-urlencoded",
                form(&[
                    ("username", "bench.operator"),
                    ("new_password", &input.manager_password),
                    ("confirm_password", &input.manager_password),
                ]),
                None,
            )
            .await?;
    }
    let login = session
        .request(
            Method::POST,
            "/login",
            "application/x-www-form-urlencoded",
            form(&[
                ("username", "bench.operator"),
                ("password", &input.manager_password),
            ]),
            None,
        )
        .await?;
    let cookie = login
        .headers()
        .get(header::SET_COOKIE)
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.split(';').next())
        .ok_or_else(|| io::Error::other("The bench admin login failed"))?;
    session.cookie = Zeroizing::new(cookie.into());
    if !resume {
        let setup = session
            .json(Method::POST, "/api/recovery/setup", json!({}), None)
            .await?;
        session
            .json(Method::POST, "/api/recovery/verify", setup, None)
            .await?;
    }
    Ok(session)
}

#[derive(Serialize, Deserialize)]
struct Plan {
    binding: [u8; 32],
    site: i64,
    device: i64,
    write: i64,
    restore: Option<i64>,
    original_server: Option<String>,
    baseline: [u8; 32],
    temporary: [u8; 32],
    observed_at: i64,
}

impl Plan {
    fn save(&self, workspace: &Path, step: &Progress) -> Result<(), Error> {
        step.start("create plan file");
        let mut file = tempfile::NamedTempFile::new_in(workspace)?;
        step.start("write plan file");
        serde_json::to_writer(file.as_file_mut(), self)?;
        step.start("sync plan file");
        file.as_file().sync_all()?;
        step.start("save plan");
        file.persist(workspace.join("plan.json"))?;
        step.start("sync plan directory");
        File::open(workspace)?.sync_all()?;
        Ok(())
    }
}

fn digest(mut document: Value, key: &[u8]) -> [u8; 32] {
    document.sort_all_objects();
    let bytes = Zeroizing::new(document.to_string());
    Sha256::new()
        .chain_update(b"manager.ntp-bench.v1:")
        .chain_update(key)
        .chain_update(bytes.as_bytes())
        .finalize()
        .into()
}

fn replace_baseline_server(config: &mut Value, temporary: &str) -> Result<String, BenchError> {
    if config.get("statusCode").is_some() || config.get("error").is_some() {
        return Err(BenchError::ConfigErrorResponse);
    }
    let servers = config
        .pointer_mut("/services/ntp/servers")
        .ok_or(BenchError::NtpServersMissing)?
        .as_array_mut()
        .ok_or(BenchError::NtpServersNotArray)?;
    let first = servers.first_mut().ok_or(BenchError::NtpServersEmpty)?;
    let original = first.as_str().ok_or(BenchError::NtpServerNotString)?;
    if original.trim().is_empty() {
        return Err(BenchError::NtpServerBlank);
    }
    if original == temporary {
        return Err(BenchError::NtpServerUnchanged);
    }
    let original = original.to_owned();
    *first = Value::String(temporary.to_owned());
    Ok(original)
}

const RESTORE_MS: i64 = DISPATCH_LEASE_MS + 10_000;
const ROUND_TRIP_MS: i64 = DISPATCH_LEASE_MS + 10_000 + RESTORE_MS;

fn require_time(start_hour: i8, end_hour: i8, budget_ms: i64) -> Result<(), Error> {
    let now = clock().utc_ms;
    if let queue::windows::Decision::Admit(window) =
        schedule(start_hour, end_hour).admission(now)?
        && window.cutoff_utc_ms - now >= budget_ms
    {
        return Ok(());
    }
    Err(BenchError::Window.into())
}

struct Bench<'a> {
    input: &'a Input,
    step: &'a Progress,
    session: Session,
    identity: ExpectedIdentity,
    credential: Credential<'a>,
    comparison_key: Zeroizing<[u8; 32]>,
}

impl Bench<'_> {
    fn config_digest(&self, config: Value) -> [u8; 32] {
        digest(config, self.comparison_key.as_ref())
    }

    fn target(&self) -> Target<'_> {
        Target {
            address: self.input.address,
            approved_pin: Some(self.input.pin),
            expected: &self.identity,
            deadline: deadline(),
        }
    }

    async fn read(&self) -> Result<Value, Error> {
        Ok(
            tachyon::read_ntp_document(&self.target(), &self.credential, &self.input.firmware)
                .await?,
        )
    }

    async fn prepare(&self, binding: [u8; 32], recover_only: bool) -> Result<Plan, Error> {
        let input = self.input;
        self.step.start("register site and device");
        let (site, device) = register(&self.session, input).await?;
        self.step.set(Step::DeviceRegistered);
        self.step.start("verify AP identity");
        let (identity, observed_at) = self
            .session
            .observe((device, site), &self.target(), &self.credential)
            .await?;
        if identity.firmware != input.firmware {
            return Err(
                io::Error::other("The observed firmware differs from the reservation").into(),
            );
        }
        self.step.set(Step::IdentityVerified);
        println!("Verified certificate, AP identity, and running firmware.");
        self.step.start("read baseline config");
        let original = self.read().await?;
        self.step.start("parse NTP field");
        let mut desired = original.clone();
        let original_server = match replace_baseline_server(&mut desired, &input.server) {
            Ok(original) if !recover_only => Some(original),
            Ok(_) => None,
            Err(BenchError::NtpServerUnchanged) if recover_only => None,
            Err(error) => return Err(error.into()),
        };
        self.step.set(Step::BaselineRead);
        if let Some(original) = &original_server {
            self.step
                .start("preview restoration of the original NTP server");
            preview(&self.session, device, original).await?;
        }
        self.step.start("admit write job");
        let write = approve(
            &self.session,
            device,
            &input.server,
            "bench-write",
            input.start_hour,
        )
        .await?;
        self.step.set(Step::JobApproved);
        Ok(Plan {
            binding,
            site,
            device,
            original_server,
            observed_at: observed_at.as_second(),
            write,
            restore: None,
            baseline: self.config_digest(original),
            temporary: self.config_digest(desired),
        })
    }

    async fn dispatch(&self, plan: &Plan, restore: bool) -> Result<(), Error> {
        let input = self.input;
        self.step.start("load approved dispatch plan");
        let (job, server, before, after, window_ms) = if restore {
            (
                plan.restore
                    .ok_or_else(|| io::Error::other("Restore job is missing"))?,
                plan.original_server
                    .as_deref()
                    .ok_or_else(|| io::Error::other("Restore server is missing"))?,
                plan.temporary,
                plan.baseline,
                RESTORE_MS,
            )
        } else {
            (
                plan.write,
                input.server.as_str(),
                plan.baseline,
                plan.temporary,
                if plan.original_server.is_none() {
                    RESTORE_MS
                } else {
                    ROUND_TRIP_MS
                },
            )
        };
        self.step.start("check dispatch window");
        require_time(input.start_hour, input.end_hour, window_ms)?;
        self.step.start("check dispatch reservation");
        reservation::check(input)?;
        let preflight = Cell::new(Ok(()));
        if !self
            .session
            .dispatch(
                (plan.site, plan.device, job),
                &schedule(input.start_hour, input.end_hour),
                &self.target(),
                &self.credential,
                &input.firmware,
                server,
                clock,
                |step| self.step.set(Step::Dispatch(step)),
                |operation, error| {
                    self.step.start(operation);
                    self.step.device_error.set(error);
                },
                |export, desired, lease| {
                    self.step.start("check bench preflight");
                    let result = if self.config_digest(export.clone()) != before
                        || self.config_digest(desired.clone()) != after
                    {
                        Err(BenchError::DocumentChanged)
                    } else if reservation::check(input).is_err() {
                        Err(BenchError::Reservation)
                    } else if require_time(input.start_hour, input.end_hour, window_ms).is_err() {
                        Err(BenchError::Window)
                    } else if lease.remaining_budget(clock().monotonic) < IO_BUDGET {
                        Err(BenchError::LeaseBudget)
                    } else {
                        self.step.set(Step::PreflightPassed);
                        Ok(())
                    };
                    let passed = result.is_ok();
                    preflight.set(result);
                    passed
                },
            )
            .await?
        {
            preflight.into_inner()?;
            return Err(if self.step.operation.get() == "dry run" {
                BenchError::DryRun
            } else {
                BenchError::Readback
            }
            .into());
        }
        self.step.set(if restore {
            Step::RestoreWriteVerified
        } else {
            Step::WriteVerified
        });
        if self.step.operation.get() == "record config applied during dry run" {
            println!("The AP applied the config during the dry run.");
        }
        println!("Executor verified the full AP config.");
        Ok(())
    }

    async fn job(&self, id: i64) -> Result<Value, Error> {
        self.session
            .json(
                Method::GET,
                &format!("/api/config-jobs/{id}"),
                Value::Null,
                None,
            )
            .await
    }

    async fn recover(&self, site: i64, job: i64) -> Result<(), Error> {
        use queue::{LeaseRequest, ScheduledClaim};

        self.step.start("claim recovery lease");
        let stop_waiting = tokio::time::Instant::now()
            + Duration::from_millis(DISPATCH_LEASE_MS.unsigned_abs())
            + Duration::from_secs(1);
        let settings = schedule(self.input.start_hour, self.input.end_hour);
        let lease = loop {
            let now = clock();
            let request = LeaseRequest::new("tachyon-bench-recovery", now, now.utc_ms + 30_000)?;
            match self
                .session
                .queue
                .claim_scheduled(&site.to_string(), job, &request, clock, &settings)
                .await?
            {
                ScheduledClaim::Recover(lease) if lease.job_id() == job => break lease,
                ScheduledClaim::Unavailable if tokio::time::Instant::now() < stop_waiting => {
                    tokio::time::sleep(Duration::from_secs(1)).await;
                }
                _ => {
                    return Err(
                        io::Error::other("The open attempt is unavailable for recovery").into(),
                    );
                }
            }
        };
        self.step.start("check recovery reservation");
        reservation::check(self.input)?;
        self.step.start("reconcile write attempt by readback");
        if !self
            .session
            .queue
            .recover_tachyon_ntp(
                &self.session.store,
                &lease,
                &self.target(),
                &self.credential,
                &self.input.firmware,
                clock,
            )
            .await?
        {
            return Err(io::Error::other("Readback did not reconcile the open attempt").into());
        }
        self.step.set(Step::AttemptReconciled);
        println!("Reconciled the open attempt from full AP readback.");
        Ok(())
    }

    async fn release_no_effect(&self, plan: &Plan) -> Result<(), Error> {
        self.step.start("read saved job state");
        let job = plan.restore.unwrap_or(plan.write);
        let status = executor::status(self.session.queue.pool(), job)
            .await?
            .ok_or(BenchError::NoOpenAttempt)?;
        let attempt = &status.0["attempt"];
        if attempt["state"] != "recovery_pending" {
            return Err(BenchError::NoOpenAttempt.into());
        }
        let attempt = id(attempt, "id")?;
        self.step.start("release the open attempt");
        let actor = format!("uid:{}", rustix::process::geteuid().as_raw());
        self.session
            .queue
            .release_tachyon_no_effect(
                &self.session.store,
                &actor,
                (job, attempt),
                &self.target(),
                &self.credential,
                &self.input.firmware,
                clock,
            )
            .await
            .map_err(|error| BenchError::Release(error.to_string()))?;
        println!("Released the AP reservation and recorded no effect.");
        Ok(())
    }

    async fn resume(&self, plan: &mut Plan) -> Result<(), Error> {
        self.step.start("read saved job state");
        let job = plan.restore.unwrap_or(plan.write);
        let mut state = self.job(job).await?;
        if state["attempt"]["state"] == "recovery_pending" {
            self.recover(plan.site, job).await?;
            state = self.job(job).await?;
        }
        if matches!(state["state"].as_str(), Some("queued" | "claimed")) {
            self.step.start("cancel saved job before dispatch");
            self.session
                .request(
                    Method::POST,
                    &format!("/api/config-jobs/{job}/cancel"),
                    "application/json",
                    Vec::new(),
                    None,
                )
                .await?;
        }
        if plan.original_server.is_none() {
            return self.verify_recovery(plan, 2).await;
        }
        self.restore(plan).await
    }

    async fn verify_recovery(&self, plan: &Plan, reads: usize) -> Result<(), Error> {
        self.step.start("verify requested recovery config");
        for _ in 0..reads {
            if self.config_digest(self.read().await?) != plan.temporary {
                return Err(BenchError::Readback.into());
            }
        }
        println!("Verified the requested NTP server and full AP config.");
        Ok(())
    }

    async fn restore(&self, plan: &mut Plan) -> Result<(), Error> {
        self.step.start("read config before restore");
        let original_server = plan
            .original_server
            .as_deref()
            .ok_or_else(|| io::Error::other("Restore server is missing"))?;
        let current = self.config_digest(self.read().await?);
        if current == plan.baseline {
            println!("Verified the full AP document against the saved baseline.");
            return Ok(());
        }
        if current != plan.temporary {
            return Err(io::Error::other("AP config differs from both saved states").into());
        }
        self.step.start("check restore window");
        require_time(self.input.start_hour, self.input.end_hour, RESTORE_MS)?;
        let prior = if let Some(job) = plan.restore {
            self.step.start("read prior restore job state");
            let state = self.job(job).await?;
            match state["state"].as_str() {
                Some("held" | "cancelled") => job,
                _ => {
                    return Err(
                        io::Error::other("The restore job state differs from the AP").into(),
                    );
                }
            }
        } else {
            0
        };
        if clock().utc_ms / 1000 - plan.observed_at >= 120 {
            self.step.start("refresh verified AP identity");
            let (identity, observed_at) = self
                .session
                .refresh((plan.device, plan.site), &self.target(), &self.credential)
                .await?;
            if identity.firmware != self.input.firmware {
                return Err(
                    io::Error::other("The observed firmware differs from the reservation").into(),
                );
            }
            plan.observed_at = observed_at.as_second();
        }
        self.step.start("admit restore job");
        plan.restore = Some(
            approve(
                &self.session,
                plan.device,
                original_server,
                &format!("bench-restore-{prior}"),
                self.input.start_hour,
            )
            .await?,
        );
        self.step.set(Step::RestoreJobApproved);
        plan.save(&self.input.workspace, self.step)?;
        self.step.set(Step::RestorePlanSaved);
        self.dispatch_restore(plan).await
    }

    async fn dispatch_restore(&self, plan: &Plan) -> Result<(), Error> {
        self.dispatch(plan, true).await?;
        self.step.start("compare restored config with baseline");
        if self.config_digest(self.read().await?) != plan.baseline {
            return Err(
                io::Error::other("Restore readback differs from the saved baseline").into(),
            );
        }
        println!("Verified the full restored document against the baseline.");
        Ok(())
    }
}

async fn run(input: &mut Input, command: Command, step: &Progress) -> Result<(), Error> {
    input.firmware = tachyon_reader::normalize_firmux(&input.firmware);
    let resume = matches!(command, Command::Resume | Command::ReleaseNoEffect);
    let recover_only = matches!(command, Command::RecoverTo);
    let binding = digest(
        json!([
            input.run_name,
            input.address,
            input.pin,
            input.serial,
            input.model,
            input.firmware,
            input.server,
            input.start_hour,
            input.end_hour,
        ]),
        &[],
    );
    let plan = if resume {
        step.start("load saved plan");
        let plan: Plan = serde_json::from_reader(File::open(input.workspace.join("plan.json"))?)?;
        if plan.binding != binding {
            return Err(io::Error::other("The input differs from the saved bench plan").into());
        }
        step.set(Step::SavedPlanLoaded);
        Some(plan)
    } else {
        step.start("check maintenance window");
        require_time(
            input.start_hour,
            input.end_hour,
            if recover_only {
                RESTORE_MS
            } else {
                ROUND_TRIP_MS
            },
        )?;
        None
    };
    step.start("open Manager session");
    let session = open(input, command).await?;
    step.set(Step::SessionOpened);
    step.start("load config comparison key");
    let (_, _, comparison_key) = session
        .store
        .snapshot_keys(&mut *session.queue.pool().acquire().await?)
        .await?;
    let bench = Bench {
        input,
        step,
        session,
        comparison_key,
        identity: ExpectedIdentity {
            model: input.model.clone(),
            role: Role::Ap,
            verified_serial: Some(input.serial.clone()),
        },
        credential: Credential {
            username: &input.username,
            password: &input.password,
        },
    };
    step.start("set bench firmware evidence");
    let (model, firmware) =
        BENCH_EVIDENCE.get_or_init(|| (input.model.clone(), input.firmware.clone()));
    if model != &input.model || firmware != &input.firmware {
        return Err(io::Error::other("Bench evidence differs from the reserved AP").into());
    }
    step.start("recheck owner reservation");
    reservation::check(input)?;
    if let Some(mut plan) = plan {
        if matches!(command, Command::ReleaseNoEffect) {
            bench.release_no_effect(&plan).await
        } else {
            bench.resume(&mut plan).await
        }
    } else {
        let mut plan = bench.prepare(binding, recover_only).await?;
        plan.save(&input.workspace, step)?;
        step.set(Step::PlanSaved);
        bench.dispatch(&plan, false).await?;
        if recover_only {
            bench.verify_recovery(&plan, 1).await
        } else {
            bench.restore(&mut plan).await
        }
    }
}

async fn register(session: &Session, input: &Input) -> Result<(i64, i64), Error> {
    session.json(Method::PUT, "/api/settings", json!({
        "schedule_enabled":"true", "timezone":"UTC", "schedule_days":"mon,tue,wed,thu,fri,sat,sun",
        "schedule_start_hour": input.start_hour.to_string(), "schedule_end_hour": input.end_hour.to_string(),
        "firmware_window_ramp_minutes":"[120]",
    }), None).await?;
    let site = id(
        &session
            .json(
                Method::POST,
                "/api/sites",
                json!({"name":"Manager-dev bench"}),
                None,
            )
            .await?,
        "id",
    )?;
    let device = id(&session.json(Method::POST, "/api/devices", json!({
        "site_id": site, "vendor": "tachyon", "model": input.model, "role": "ap",
        "ip": input.address.ip(), "username": input.username, "password": input.password,
    }), None).await?, "id")?;
    Ok((site, device))
}

fn id(body: &Value, field: &str) -> Result<i64, Error> {
    body[field]
        .as_i64()
        .ok_or_else(|| io::Error::other("Manager response has no ID").into())
}

async fn preview(session: &Session, device: i64, server: &str) -> Result<(Value, Value), Error> {
    let draft = json!({
        "scope": {"level": "ap", "id": device.to_string()},
        "apply_method": "read-modify-write",
        "standard": {"ntp": server},
    });
    let preview = session
        .json(
            Method::POST,
            "/api/config-jobs/preview",
            draft.clone(),
            None,
        )
        .await?;
    if preview["change_class"] != "Safe" {
        return Err(BenchError::PreviewHeld.into());
    }
    Ok((draft, preview["proof"].clone()))
}

async fn approve(
    session: &Session,
    device: i64,
    server: &str,
    key: &str,
    start_hour: i8,
) -> Result<i64, Error> {
    let (draft, proof) = preview(session, device, server).await?;
    let approved = session
        .json(
            Method::POST,
            "/api/config-jobs/approve",
            json!({"draft": draft, "proof": proof}),
            Some(key),
        )
        .await?;
    let job_id = id(&approved, "job_id")?;
    if std::env::var("ACCEPTANCE_TARGET").is_ok_and(|target| target == "rust") {
        test_arming::arm_acceptance_job(session, job_id, start_hour).await?;
    }
    Ok(job_id)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn failure_message_omits_nested_error_details() {
        let details = "192.0.2.1 fixture-serial fixture-password fixture-pin fixture-config";
        let error: Error =
            queue::QueueError::Storage(sqlx::Error::Io(io::Error::other(details))).into();
        let step = Progress::new();
        step.set(Step::Dispatch(DispatchStep::LeaseClaimed));
        step.start("load dispatch context");
        assert_eq!(
            step.failure_message(error.as_ref()),
            "Bench failed during load dispatch context (Queue::Storage). Last completed step: dispatch lease claimed."
        );
    }

    #[test]
    fn reports_the_operation_and_io_kind_when_plan_rename_fails() {
        let workspace = tempfile::tempdir().unwrap();
        fs::create_dir(workspace.path().join("plan.json")).unwrap();
        let plan = Plan {
            binding: [0; 32],
            site: 1,
            device: 1,
            write: 1,
            restore: None,
            original_server: Some("fixture-server.example".into()),
            baseline: [0; 32],
            temporary: [1; 32],
            observed_at: 0,
        };
        let step = Progress::new();
        step.set(Step::JobApproved);
        let error = plan.save(workspace.path(), &step).unwrap_err();
        assert_eq!(
            step.failure_message(error.as_ref()),
            "Bench failed during save plan (IsADirectory). Last completed step: write job approved."
        );
    }

    #[test]
    fn replaces_only_the_first_server_in_a_tachyon_export() {
        let mut config = json!({
            "services": {"ntp": {"enabled": true, "servers": ["old.example", "backup.example"]}},
            "system": {"hostname": "fixture-ap"}
        });
        assert_eq!(
            replace_baseline_server(&mut config, "new.example").unwrap(),
            "old.example"
        );
        assert_eq!(
            config,
            json!({
                "services": {"ntp": {"enabled": true, "servers": ["new.example", "backup.example"]}},
                "system": {"hostname": "fixture-ap"}
            })
        );
    }

    #[test]
    fn separates_missing_server_list_from_an_already_selected_server() {
        let step = Progress::new();
        step.set(Step::IdentityVerified);
        step.start("parse NTP field");
        for (mut config, variant) in [
            (
                json!({"services": {"ntp": {"enabled": false}}}),
                "NtpServersMissing",
            ),
            (
                json!({"services": {"ntp": {"servers": []}}}),
                "NtpServersEmpty",
            ),
            (
                json!({"services": {"ntp": {"servers": ["new.example"]}}}),
                "NtpServerUnchanged",
            ),
            (
                json!({"statusCode": 500, "error": "fixture-config"}),
                "ConfigErrorResponse",
            ),
        ] {
            let before = config.clone();
            let error = replace_baseline_server(&mut config, "new.example").unwrap_err();
            let message = step.failure_message(&error);
            assert!(
                message.starts_with(&format!("Bench failed during parse NTP field ({variant}:"))
            );
            assert!(!message.contains("new.example"));
            assert!(!message.contains("fixture-config"));
            assert_eq!(config, before);
        }
    }
}

#[cfg(test)]
#[path = "ntp_support/readback_tests.rs"]
mod readback_tests;
