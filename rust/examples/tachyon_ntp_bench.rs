//! Run the NTP round trip on an owner-reserved Manager-dev AP.
//!
//! From rust/, run `cargo run --locked --example tachyon_ntp_bench` and supply
//! one line on stdin with the path to a private JSON file (mode 0600).
//! The file contains `tachyon_ntp_owner_reservation` ("Manager-dev/<reservation-id>"),
//! `workspace` (a new absolute directory for Manager state and audit),
//! `address` (the reserved AP socket on port 443), `pin` (32 SHA-256 bytes),
//! `model`, `firmware`, `serial`, `username`, `password`, `manager_password`
//! (for the isolated Manager workspace), `server`
//! (the temporary NTP server), and `start_hour` and `end_hour` (UTC bench window).
//! Keep the workspace for readback and recovery if any step fails.

include!("ntp_support/modules.rs");

pub mod tachyon {
    pub use super::tachyon_reader::{NTP_SERVER, dry_run_ntp, poll, read_config};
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

use std::os::unix::fs::{DirBuilderExt, PermissionsExt};
use std::{
    fs::{self, File},
    io,
    net::SocketAddr,
    path::PathBuf,
    sync::OnceLock,
};

use axum::http::{Method, header};
use serde::Deserialize;
use serde_json::{Value, json};
use zeroize::Zeroizing;

use read_contract::{Credential, ExpectedIdentity, Fingerprint, Role, Target};
use session::{Error, Session, clock, deadline, schedule};

static BENCH_EVIDENCE: OnceLock<(String, String)> = OnceLock::new();

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Input {
    tachyon_ntp_owner_reservation: String,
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
    if !metadata.is_file() || metadata.permissions().mode() & 0o777 != 0o600 {
        return Err(io::Error::other("Use a private bench input file with mode 0600").into());
    }
    let input: Input = serde_json::from_reader(io::BufReader::new(file))?;
    let reserved = input
        .tachyon_ntp_owner_reservation
        .strip_prefix("Manager-dev/")
        .is_some_and(|id| {
            !id.is_empty()
                && id
                    .bytes()
                    .all(|c| c.is_ascii_alphanumeric() || b"-_".contains(&c))
        });
    if !reserved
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
    let Ok(input) = input() else {
        eprintln!("Bench refused. Check the private input file and Manager-dev owner reservation.");
        return std::process::ExitCode::FAILURE;
    };
    if run(input).await.is_err() {
        eprintln!(
            "Bench failed. Check the last completed step and keep the workspace for recovery."
        );
        return std::process::ExitCode::FAILURE;
    }
    std::process::ExitCode::SUCCESS
}

async fn open(input: &Input) -> Result<Session, Error> {
    fs::DirBuilder::new().mode(0o700).create(&input.workspace)?;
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
    let setup = session
        .json(Method::POST, "/api/recovery/setup", json!({}), None)
        .await?;
    session
        .json(Method::POST, "/api/recovery/verify", setup, None)
        .await?;
    Ok(session)
}

async fn run(input: Input) -> Result<(), Error> {
    let session = open(&input).await?;
    let settings = schedule(input.start_hour, input.end_hour);
    if !matches!(
        settings.admission(clock().utc_ms)?,
        queue::windows::Decision::Admit(_)
    ) {
        return Err(io::Error::other("The bench window is closed").into());
    }
    let (site, device) = register(&session, &input).await?;
    let identity = ExpectedIdentity {
        model: input.model,
        role: Role::Ap,
        verified_serial: Some(input.serial),
    };
    let target = || Target {
        address: input.address,
        approved_pin: Some(input.pin),
        expected: &identity,
        deadline: deadline(),
    };
    let credential = Credential {
        username: &input.username,
        password: &input.password,
    };
    let (observed, _) = session
        .observe((device, site), &target(), &credential)
        .await?;
    if observed.firmware != input.firmware {
        return Err(io::Error::other("The observed firmware differs from the reservation").into());
    }
    println!("Verified certificate, AP identity, and running firmware.");

    let original = Value::Object(tachyon::read_config(target(), &credential).await?);
    let Some(change) =
        tachyon::dry_run_ntp(&target(), &credential, &input.firmware, &input.server).await?
    else {
        return Err(io::Error::other("Use a different temporary NTP server").into());
    };
    if original
        .pointer(tachyon::NTP_SERVER)
        .and_then(Value::as_str)
        != Some(&change.before)
    {
        return Err(io::Error::other("The NTP baseline changed during the dry run").into());
    }
    let mut desired = original.clone();
    *desired
        .pointer_mut(tachyon::NTP_SERVER)
        .ok_or_else(|| io::Error::other("The baseline has no first NTP server"))? =
        Value::String(change.after);
    println!("Verified the dry run changed only the first NTP server.");

    BENCH_EVIDENCE
        .set((identity.model.clone(), input.firmware.clone()))
        .map_err(|_| io::Error::other("Bench evidence is already set"))?;
    let write = approve(&session, device, &input.server, "bench-write").await?;
    let restore = approve(&session, device, &change.before, "bench-restore").await?;
    if !session
        .dispatch(
            (site, device, write),
            &settings,
            &target(),
            &credential,
            &input.firmware,
            &input.server,
            clock,
        )
        .await?
    {
        return Err(io::Error::other("The write requires executor recovery").into());
    }
    let matched = tachyon::read_config(target(), &credential)
        .await
        .is_ok_and(|config| Value::Object(config) == desired);
    println!("Executor verified the write. Independent full readback match: {matched}.");

    if !session
        .dispatch(
            (site, device, restore),
            &settings,
            &target(),
            &credential,
            &input.firmware,
            &change.before,
            clock,
        )
        .await?
    {
        return Err(io::Error::other("The restore requires executor recovery").into());
    }
    let restored = Value::Object(tachyon::read_config(target(), &credential).await?) == original;
    if restored {
        println!("Verified the full restored document against the baseline.");
    }
    if !matched || !restored {
        return Err(io::Error::other("Full-document readback differs").into());
    }
    Ok(())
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

async fn approve(session: &Session, device: i64, server: &str, key: &str) -> Result<i64, Error> {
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
    let approved = session
        .json(
            Method::POST,
            "/api/config-jobs/approve",
            json!({"draft": draft, "proof": preview["proof"]}),
            Some(key),
        )
        .await?;
    id(&approved, "job_id")
}
