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

include!("ntp_support/modules.rs");

#[path = "ntp_support/reservation.rs"]
mod reservation;

pub mod tachyon {
    pub use super::tachyon_reader::{NTP_SERVER, poll, read_config};
    pub(crate) use super::tachyon_reader::{prepare_ntp, read_ntp_document};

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
    path::PathBuf,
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
    DISPATCH_LEASE_MS, DispatchStep, Error, IO_BUDGET, Session, clock, deadline, schedule,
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
    DryRunPassed,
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
            Self::DryRunPassed => "dry run passed",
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
    #[error("config document changed")]
    DocumentChanged,
    #[error("dispatch lease has insufficient time")]
    LeaseBudget,
    #[error("write readback unconfirmed")]
    Readback,
}

fn failure_message(error: &(dyn std::error::Error + 'static), step: Step) -> String {
    use queue::QueueError;

    let step = step.name();
    if let Some(error) = error.downcast_ref::<BenchError>() {
        return format!("Bench failed ({error}). Last completed step: {step}.");
    }
    let kind = match error.downcast_ref::<QueueError>() {
        Some(QueueError::TransitionRejected) => "queue transition rejected",
        Some(QueueError::Storage(_)) => "queue storage error",
        Some(QueueError::Commit(_)) => "queue commit error",
        Some(QueueError::Window(_)) => "invalid queue window",
        Some(_) => "queue error",
        None if error.is::<ReadError>() => "device read error",
        None if error.is::<recovery::StoreError>() => "recovery store error",
        None if error.is::<sqlx::Error>() => "database error",
        None if error.is::<serde_json::Error>() => "JSON error",
        None if error.is::<queue::windows::WindowError>() => "invalid bench window",
        None if error.is::<io::Error>() => "I/O or bench state error",
        None => "bench error",
    };
    format!("Bench failed ({kind}). Last completed step: {step}.")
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

fn input() -> Result<Input, Error> {
    let mut path = String::new();
    io::stdin().read_line(&mut path)?;
    let file = File::open(path.trim_end())?;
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
    let step = Cell::new(Step::None);
    if let Err(error) = run_command(&step).await {
        eprintln!("{}", failure_message(error.as_ref(), step.get()));
        return std::process::ExitCode::FAILURE;
    }
    std::process::ExitCode::SUCCESS
}

async fn run_command(step: &Cell<Step>) -> Result<(), Error> {
    let input = input()?;
    step.set(Step::InputRead);
    let resume = match std::env::args().skip(1).collect::<Vec<_>>().as_slice() {
        [] => false,
        [arg] if arg == "--resume" => true,
        _ => return Err(BenchError::Arguments.into()),
    };
    reservation::check(&input).map_err(|_| BenchError::Reservation)?;
    step.set(Step::ReservationVerified);
    run(&input, resume, step).await
}

async fn open(input: &Input, resume: bool) -> Result<Session, Error> {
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
    let mut session = Session::open(
        database.pool(),
        store,
        Zeroizing::new(String::new()),
        &url::Url::parse("http://127.0.0.1")?,
    )
    .await?;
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
            form(&[("username", "admin"), ("password", &input.manager_password)]),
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
    original_server: String,
    baseline: [u8; 32],
    temporary: [u8; 32],
    observed_at: i64,
}

impl Plan {
    fn save(&self, input: &Input) -> Result<(), Error> {
        let mut file = tempfile::NamedTempFile::new_in(&input.workspace)?;
        serde_json::to_writer(file.as_file_mut(), self)?;
        file.as_file().sync_all()?;
        file.persist(input.workspace.join("plan.json"))?;
        File::open(&input.workspace)?.sync_all()?;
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
    step: &'a Cell<Step>,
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
        Ok(Value::Object(
            tachyon::read_config(self.target(), &self.credential).await?,
        ))
    }

    async fn prepare(&self, binding: [u8; 32]) -> Result<Plan, Error> {
        let input = self.input;
        let (site, device) = register(&self.session, input).await?;
        self.step.set(Step::DeviceRegistered);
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
        let original = self.read().await?;
        let original_server = original
            .pointer(tachyon::NTP_SERVER)
            .and_then(Value::as_str)
            .filter(|value| *value != input.server)
            .ok_or_else(|| io::Error::other("Use a different temporary NTP server"))?
            .to_owned();
        let mut desired = original.clone();
        *desired
            .pointer_mut(tachyon::NTP_SERVER)
            .ok_or_else(|| io::Error::other("The baseline has no first NTP server"))? =
            Value::String(input.server.clone());
        self.step.set(Step::BaselineRead);
        preview(&self.session, device, &original_server).await?;
        let write = approve(&self.session, device, &input.server, "bench-write").await?;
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
        let (job, server, before, after, window_ms) = if restore {
            (
                plan.restore
                    .ok_or_else(|| io::Error::other("Restore job is missing"))?,
                plan.original_server.as_str(),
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
                ROUND_TRIP_MS,
            )
        };
        require_time(input.start_hour, input.end_hour, window_ms)?;
        reservation::check(input).map_err(|_| BenchError::Reservation)?;
        let preflight = Cell::new(Err(BenchError::DryRun));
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
                |export, desired, lease| {
                    self.step.set(Step::DryRunPassed);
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
            return Err(preflight
                .into_inner()
                .err()
                .unwrap_or(BenchError::Readback)
                .into());
        }
        self.step.set(if restore {
            Step::RestoreWriteVerified
        } else {
            Step::WriteVerified
        });
        println!("Executor verified the AP dry run, write, and full readback.");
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

        let stop_waiting = tokio::time::Instant::now() + Duration::from_secs(31);
        let settings = schedule(self.input.start_hour, self.input.end_hour);
        let lease = loop {
            let now = clock();
            let request = LeaseRequest::new(
                "tachyon-bench-recovery",
                now,
                now.utc_ms + DISPATCH_LEASE_MS,
            )?;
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
        reservation::check(self.input).map_err(|_| BenchError::Reservation)?;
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

    async fn resume(&self, plan: &mut Plan) -> Result<(), Error> {
        let job = plan.restore.unwrap_or(plan.write);
        let state = self.job(job).await?;
        if state["attempt"]["state"] == "recovery_pending" {
            self.recover(plan.site, job).await?;
        } else if matches!(state["state"].as_str(), Some("queued" | "claimed")) {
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
        self.restore(plan).await
    }

    async fn restore(&self, plan: &mut Plan) -> Result<(), Error> {
        let current = self.config_digest(self.read().await?);
        if current == plan.baseline {
            println!("Verified the full AP document against the saved baseline.");
            return Ok(());
        }
        if current != plan.temporary {
            return Err(io::Error::other("AP config differs from both saved states").into());
        }
        require_time(self.input.start_hour, self.input.end_hour, RESTORE_MS)?;
        let prior = if let Some(job) = plan.restore {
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
        plan.restore = Some(
            approve(
                &self.session,
                plan.device,
                &plan.original_server,
                &format!("bench-restore-{prior}"),
            )
            .await?,
        );
        self.step.set(Step::RestoreJobApproved);
        plan.save(self.input)?;
        self.step.set(Step::RestorePlanSaved);
        self.dispatch_restore(plan).await
    }

    async fn dispatch_restore(&self, plan: &Plan) -> Result<(), Error> {
        self.dispatch(plan, true).await?;
        if self.config_digest(self.read().await?) != plan.baseline {
            return Err(
                io::Error::other("Restore readback differs from the saved baseline").into(),
            );
        }
        println!("Verified the full restored document against the baseline.");
        Ok(())
    }
}

async fn run(input: &Input, resume: bool, step: &Cell<Step>) -> Result<(), Error> {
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
        let plan: Plan = serde_json::from_reader(File::open(input.workspace.join("plan.json"))?)?;
        if plan.binding != binding {
            return Err(io::Error::other("The input differs from the saved bench plan").into());
        }
        step.set(Step::SavedPlanLoaded);
        Some(plan)
    } else {
        require_time(input.start_hour, input.end_hour, ROUND_TRIP_MS)?;
        None
    };
    let session = open(input, resume).await?;
    step.set(Step::SessionOpened);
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
    BENCH_EVIDENCE
        .set((input.model.clone(), input.firmware.clone()))
        .map_err(|_| io::Error::other("Bench evidence is already set"))?;
    reservation::check(input).map_err(|_| BenchError::Reservation)?;
    if let Some(mut plan) = plan {
        bench.resume(&mut plan).await
    } else {
        let mut plan = bench.prepare(binding).await?;
        plan.save(input)?;
        step.set(Step::PlanSaved);
        bench.dispatch(&plan, false).await?;
        bench.restore(&mut plan).await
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
        return Err(io::Error::other("Manager held the bench preview").into());
    }
    Ok((draft, preview["proof"].clone()))
}

async fn approve(session: &Session, device: i64, server: &str, key: &str) -> Result<i64, Error> {
    let (draft, proof) = preview(session, device, server).await?;
    let approved = session
        .json(
            Method::POST,
            "/api/config-jobs/approve",
            json!({"draft": draft, "proof": proof}),
            Some(key),
        )
        .await?;
    id(&approved, "job_id")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn failure_message_omits_nested_error_details() {
        let details = "192.0.2.1 fixture-serial fixture-password fixture-pin fixture-config";
        let error: Error =
            queue::QueueError::Storage(sqlx::Error::Io(io::Error::other(details))).into();
        assert_eq!(
            failure_message(error.as_ref(), Step::Dispatch(DispatchStep::LeaseClaimed)),
            "Bench failed (queue storage error). Last completed step: dispatch lease claimed."
        );
    }
}
