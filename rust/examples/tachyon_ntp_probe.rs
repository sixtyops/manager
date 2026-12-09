//! Run one Tachyon NTP write against an acceptance workspace and a loopback fake.

#[path = "../src/admission/mod.rs"]
mod admission;
#[path = "../src/audit/mod.rs"]
mod audit;
#[path = "../src/auth/mod.rs"]
mod auth;
#[path = "../src/bootstrap/mod.rs"]
mod bootstrap;
#[path = "../src/config/mod.rs"]
mod config;
#[path = "../src/config_preview/mod.rs"]
mod config_preview;
#[path = "../src/executor/mod.rs"]
mod executor;
#[path = "../src/firmware/mod.rs"]
mod firmware;
#[path = "../src/health/mod.rs"]
mod health;
#[path = "../src/queue/mod.rs"]
pub mod queue;
#[path = "../src/devices/read_contract/mod.rs"]
pub mod read_contract;
#[path = "../src/recovery/mod.rs"]
pub mod recovery;
#[path = "../src/secrets/mod.rs"]
mod secrets;
#[path = "../src/snapshots/mod.rs"]
pub mod snapshots;
#[path = "../src/stop/mod.rs"]
mod stop;
#[path = "../src/system_backup/mod.rs"]
mod system_backup;
#[path = "../src/devices/tachyon/read.rs"]
pub mod tachyon_reader;
pub mod tachyon {
    pub(crate) use super::tachyon_reader::{NTP_SERVER, prepare_ntp, read_ntp_document};
    pub use super::tachyon_reader::{poll, read_config};
    pub(crate) const NTP_EVIDENCE_FIRMWARE: Option<&str> =
        match super::tachyon_reader::NTP_EVIDENCE_FIRMWARE {
            None => Some(super::FIRMWARE),
            enabled => enabled,
        };
}

pub use bootstrap::{StartupError, serve};
pub use config::ConfigError;

#[cfg(test)]
#[path = "../src/devices/cambium/read.rs"]
mod cambium;

use std::{
    io,
    net::SocketAddr,
    num::NonZeroUsize,
    path::{Path, PathBuf},
    time::{Duration, Instant},
};

use jiff::{Timestamp, civil::Weekday, tz::TimeZone};
use serde::Deserialize;
use serde_json::{Value, json};
use sqlx::sqlite::{SqliteConnectOptions, SqlitePoolOptions};
use zeroize::Zeroizing;

use queue::{
    ClaimWriter, ClockReading, DispatchFence, LeaseRequest, Queue, ScheduledClaim,
    windows::{ScheduleZone, WindowSettings},
};
use read_contract::{Credential, ExpectedIdentity, Fingerprint, Role, Target};
use recovery::SecretStore;

const FIRMWARE: &str = "acceptance-ntp-1";
type ProbeError = Box<dyn std::error::Error + Send + Sync>;

#[derive(Deserialize)]
struct Input {
    database: PathBuf,
    site_id: i64,
    target_id: i64,
    job_id: Option<i64>,
    fake: SocketAddr,
    pin: Fingerprint,
    start_hour: i8,
    end_hour: i8,
    username: String,
    password: Zeroizing<String>,
}

#[tokio::main(flavor = "current_thread")]
async fn main() -> Result<(), ProbeError> {
    if std::env::args().nth(1).as_deref() == Some("--serve") {
        if !config::Config::load()
            .await?
            .bind_address()
            .ip()
            .is_loopback()
        {
            return Err(io::Error::other("The probe HTTP server requires loopback").into());
        }
        serve().await?;
        return Ok(());
    }
    let Ok(input) = serde_json::from_reader(io::stdin().lock()) else {
        return Err(io::Error::other("invalid_acceptance_tachyon_ntp_clock_input").into());
    };
    println!("{}", step(input).await?);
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
    let identity = ExpectedIdentity {
        model: "TNA-301".into(),
        role: Role::Ap,
        verified_serial: Some("<SERIAL_AP>".into()),
    };
    let target = Target {
        address: input.fake,
        approved_pin: Some(input.pin),
        expected: &identity,
        deadline: tokio::time::Instant::now() + Duration::from_secs(8),
    };
    let credential = Credential {
        username: &input.username,
        password: &input.password,
    };
    let Some(job) = input.job_id else {
        let read_contract::ReadOutcome::Verified {
            identity,
            observed_at,
        } = tachyon::poll(target, &credential).await?
        else {
            return Err(io::Error::other("The fake identity was not verified").into());
        };
        let updated = sqlx::query(
            "UPDATE devices SET verified_serial = ?, firmware_version = ?, pinned_fingerprint = ?,
                 observed_at = ?, last_seen_at = ?, measured_status = 'online'
             WHERE id = ? AND ip = ? AND model = 'TNA-301' AND vendor = 'tachyon'",
        )
        .bind(identity.serial)
        .bind(identity.firmware)
        .bind(input.pin.as_slice())
        .bind(observed_at.as_second())
        .bind(observed_at.as_second())
        .bind(input.target_id)
        .bind(input.fake.ip().to_string())
        .execute(&pool)
        .await?;
        if updated.rows_affected() != 1 {
            return Err(io::Error::other("Register the loopback device through HTTP first").into());
        }
        return Ok(json!({"state": "observed"}));
    };

    dispatch(&input, database, keys, pool, job, &target, &credential).await
}

async fn dispatch(
    input: &Input,
    database: PathBuf,
    keys: PathBuf,
    pool: sqlx::SqlitePool,
    job: i64,
    target: &Target<'_>,
    credential: &Credential<'_>,
) -> Result<Value, ProbeError> {
    let clock = || ClockReading {
        utc_ms: Timestamp::now().as_millisecond(),
        monotonic: Instant::now(),
    };
    let queue = Queue::new(pool.clone(), ClaimWriter, clock).await?;
    let mut backups = database.into_os_string();
    backups.push(".backups");
    let store = SecretStore::open(pool.clone(), keys, backups.into()).await?;
    let now = clock();
    let request = LeaseRequest::new("tachyon-ntp-probe", now, now.utc_ms + 10_000)?;
    let settings = WindowSettings {
        enabled: true,
        zone: ScheduleZone::Named(TimeZone::UTC),
        days: &[
            Weekday::Monday,
            Weekday::Tuesday,
            Weekday::Wednesday,
            Weekday::Thursday,
            Weekday::Friday,
            Weekday::Saturday,
            Weekday::Sunday,
        ],
        start_hour: input.start_hour,
        end_hour: input.end_hour,
        ramp_minutes: &[120],
        ordinal: NonZeroUsize::MIN.saturating_add(1),
        stored_cutoff: None,
    };
    let ScheduledClaim::Ready { lease, .. } = queue
        .claim_scheduled(&input.site_id.to_string(), job, &request, clock, &settings)
        .await?
    else {
        return Err(io::Error::other("The probe could not claim the approved job").into());
    };
    let digest: Vec<u8> =
        sqlx::query_scalar("SELECT intent_digest FROM config_job_admission WHERE job_id = ?")
            .bind(job)
            .fetch_one(&pool)
            .await?;
    let fence = DispatchFence {
        ap_id: input.target_id,
        intent_digest: &digest,
        restore_epoch: queue.restore_epoch().await?,
    };
    let verified = queue
        .execute_tachyon_ntp(
            &store,
            &lease,
            input.target_id,
            &fence,
            target,
            credential,
            FIRMWARE,
            "time.new.example",
            clock,
        )
        .await?;
    Ok(json!({"verified": verified}))
}
