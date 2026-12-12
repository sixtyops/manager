//! Run one configuration executor step against a loopback fake.

use std::{
    future::pending,
    io,
    net::SocketAddr,
    num::NonZeroUsize,
    path::{Path, PathBuf},
    sync::atomic::{AtomicI64, Ordering::Relaxed},
    time::{Duration, Instant},
};

use jiff::{civil::Weekday, tz::TimeZone};
use reqwest::{Client, redirect::Policy};
use serde::Deserialize;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use sixtyops_manager::queue::{
    AttemptOutcome, ClaimWriter, ClockReading, DispatchFence, Lease, LeaseRequest, Queue,
    QueueError, ScheduledClaim,
    windows::{Admission, ScheduleZone, WindowSettings},
};
use sixtyops_manager::recovery::SecretStore;
use sqlx::{
    SqlitePool,
    sqlite::{SqliteConnectOptions, SqlitePoolOptions},
};
use tokio::sync::oneshot;

const LEASE_MS: i64 = 10_000;
const DESIRED_NTP: &str = "192.0.2.13";
type ProbeError = Box<dyn std::error::Error + Send + Sync>;

#[derive(Deserialize)]
struct Input {
    database: PathBuf,
    site_id: String,
    job_id: i64,
    target_id: i64,
    fake: SocketAddr,
    utc_ms: i64,
    fault: Fault,
}

#[derive(Clone, Copy, Deserialize)]
#[serde(rename_all = "snake_case")]
enum Fault {
    None,
    SeedUnknownAttempt,
    AbortBeforeCommit,
    CrashAfterDispatch,
    JumpWhilePending,
}

struct Fake {
    client: Client,
    address: SocketAddr,
}

impl Fake {
    fn new(address: SocketAddr) -> Result<Self, ProbeError> {
        if !address.ip().is_loopback() {
            return Err(io::Error::other("The fake must use a loopback address").into());
        }
        Ok(Self {
            client: Client::builder()
                .no_proxy()
                .redirect(Policy::none())
                .build()?,
            address,
        })
    }

    fn path(&self, target: i64, attempt: i64) -> String {
        format!("http://{}/fake-config/{target}/{attempt}", self.address)
    }

    async fn write(&self, target: i64, attempt: i64) -> bool {
        self.client
            .post(self.path(target, attempt))
            .body(DESIRED_NTP)
            .send()
            .await
            .is_ok_and(|reply| reply.status().is_success())
    }

    async fn read(&self, target: i64, attempt: i64) -> Option<AttemptOutcome> {
        let Ok(reply) = self.client.get(self.path(target, attempt)).send().await else {
            return None;
        };
        if !reply.status().is_success() {
            return None;
        }
        match reply.text().await.as_deref() {
            Ok("desired") => Some(AttemptOutcome::Succeeded),
            Ok("no_effect") => Some(AttemptOutcome::NoEffect),
            _ => None,
        }
    }
}

#[tokio::main(flavor = "current_thread")]
async fn main() {
    #[expect(
        deprecated,
        reason = "The probe uses the workspace ring provider for its loopback client"
    )]
    let _ = rustls::crypto::ring::default_provider().install_default();
    let output = match serde_json::from_reader::<_, Input>(io::stdin().lock()) {
        Ok(input) => match supervise(input).await {
            Ok(result) => result,
            Err(error) => json!({"error": error.to_string()}),
        },
        Err(_) => json!({"error": "invalid_acceptance_executor_recovery_clock_input"}),
    };
    println!("{output}");
}

async fn supervise(input: Input) -> Result<Value, ProbeError> {
    let (ready, reached) = oneshot::channel();
    let abort = matches!(input.fault, Fault::AbortBeforeCommit);
    let worker = tokio::spawn(run(input, ready));
    if abort && reached.await.is_ok() {
        worker.abort();
        return match worker.await {
            Err(error) if error.is_cancelled() => Ok(json!({"state": "aborted"})),
            _ => Err(io::Error::other("The supervisor did not observe the task abort").into()),
        };
    }
    worker.await?
}

fn test_workspace(database: &Path) -> Result<PathBuf, ProbeError> {
    let workspace = database
        .parent()
        .filter(|data| data.ends_with("data"))
        .and_then(Path::parent)
        .filter(|dir| {
            dir.file_name()
                .is_some_and(|name| name.to_string_lossy().starts_with("manager-acceptance-"))
        })
        .filter(|dir| {
            ["/tmp", "/var/tmp"].iter().any(|root| {
                std::fs::canonicalize(root).is_ok_and(|root| dir.parent() == Some(root.as_path()))
            })
        });
    workspace
        .map(Path::to_path_buf)
        .ok_or_else(|| io::Error::other("The probe requires an acceptance workspace").into())
}

async fn run(mut input: Input, ready: oneshot::Sender<()>) -> Result<Value, ProbeError> {
    let fake = Fake::new(input.fake)?;
    input.database = tokio::fs::canonicalize(&input.database).await?;
    let workspace = test_workspace(&input.database)?;
    let pool = SqlitePoolOptions::new()
        .max_connections(1)
        .connect_with(
            SqliteConnectOptions::new()
                .filename(&input.database)
                .busy_timeout(Duration::from_secs(5)),
        )
        .await?;
    let wall = AtomicI64::new(input.utc_ms);
    let clock = || ClockReading {
        utc_ms: wall.load(Relaxed),
        monotonic: Instant::now(),
    };
    let queue = Queue::new(pool.clone(), ClaimWriter, clock).await?;
    let request = lease_request("executor-probe", clock())?;
    let settings = WindowSettings {
        enabled: true,
        zone: ScheduleZone::Named(TimeZone::get("America/Chicago")?),
        days: &[Weekday::Sunday],
        start_hour: 2,
        end_hour: 4,
        ramp_minutes: &[120],
        ordinal: NonZeroUsize::MIN,
        stored_cutoff: None,
    };
    let lease = match queue
        .claim_scheduled(&input.site_id, input.job_id, &request, clock, &settings)
        .await?
    {
        ScheduledClaim::Ready { lease, window } => {
            if matches!(
                input.fault,
                Fault::SeedUnknownAttempt | Fault::CrashAfterDispatch | Fault::JumpWhilePending
            ) {
                let attempt = seed_unknown_attempt(&pool, &input, &lease, window).await?;
                let (_, blocked) = tokio::join!(
                    biased;
                    fake.write(input.target_id, attempt),
                    async {
                        if !matches!(input.fault, Fault::JumpWhilePending) {
                            return None;
                        }
                        wall.fetch_add(86_400_000, Relaxed);
                        let second = lease_request("jump-claim", clock()).ok()?;
                        Some(matches!(queue.claim(&input.site_id, &second, clock).await, Ok(None)))
                    }
                );
                if matches!(input.fault, Fault::CrashAfterDispatch) {
                    std::process::exit(75);
                }
                return Ok(json!({"state": "pending", "blocked": blocked}));
            }

            return try_unapproved_dispatch(pool, &queue, &lease, &fake, &input, &workspace, clock)
                .await;
        }
        ScheduledClaim::Recover(lease) if lease.job_id() == input.job_id => lease,
        _ => return Ok(json!({"state": "unavailable"})),
    };

    let resolved = queue
        .reconcile_config(&lease, clock, async |target, attempt| {
            let evidence = fake.read(target, attempt).await;
            if matches!(input.fault, Fault::AbortBeforeCommit) {
                let _ = ready.send(());
                pending::<()>().await;
            }
            evidence
        })
        .await?;
    Ok(json!({
        "state": if resolved { "resolved" } else { "pending" },
        "blocked": null,
    }))
}

async fn try_unapproved_dispatch(
    pool: SqlitePool,
    queue: &Queue<ClaimWriter>,
    lease: &Lease,
    fake: &Fake,
    input: &Input,
    workspace: &Path,
    clock: impl Fn() -> ClockReading,
) -> Result<Value, ProbeError> {
    let digest = Sha256::digest(
        json!({"changes": {"ntp": DESIRED_NTP}, "device_id": input.target_id.to_string()})
            .to_string(),
    );
    let fence = DispatchFence {
        ap_id: input.target_id,
        intent_digest: &digest,
        restore_epoch: queue.restore_epoch().await?,
    };
    let mut backup_dir = input.database.as_os_str().to_owned();
    backup_dir.push(".backups");
    let store = SecretStore::open(pool, workspace.join("keys"), backup_dir.into()).await?;
    let dispatch = queue
        .dispatch_config(
            &store,
            lease,
            input.target_id,
            &fence,
            clock,
            async |permit| fake.write(permit.target_id(), permit.attempt_id()).await,
        )
        .await;
    match dispatch {
        Err(QueueError::TransitionRejected | QueueError::HardwareArmingRequired) => {
            Ok(json!({"state": "denied"}))
        }
        Err(error) => Err(error.into()),
        Ok(_) => Err(io::Error::other("An unapproved attempt received a permit").into()),
    }
}

// Recreate the durable state of an older executor after it lost a write reply.
async fn seed_unknown_attempt(
    pool: &SqlitePool,
    input: &Input,
    lease: &Lease,
    window: Admission,
) -> Result<i64, ProbeError> {
    let mut tx = pool.begin_with("BEGIN IMMEDIATE").await?;
    let attempt: i64 = sqlx::query_scalar(
        "INSERT INTO audit_events (actor, request_id, action, target, detail_json)
         SELECT actor, request_id, 'write', job_id,
                json_object('result', 'started', 'target_id', ?)
         FROM config_job_admission WHERE job_id = ? AND dispatch_audit_id IS NULL
         AND NOT EXISTS (SELECT 1 FROM config_write_attempts WHERE job_id = ?)
         RETURNING id",
    )
    .bind(input.target_id)
    .bind(lease.job_id())
    .bind(lease.job_id())
    .fetch_one(&mut *tx)
    .await?;
    sqlx::query(
        "INSERT INTO config_write_attempts
           (id, job_id, target_id, ap_id, lease_generation, intent_digest, started_at)
         SELECT ?, job_id, ?, ?, ?, intent_digest, ? FROM config_job_admission WHERE job_id = ?",
    )
    .bind(attempt)
    .bind(input.target_id)
    .bind(input.target_id)
    .bind(lease.generation())
    .bind(input.utc_ms)
    .bind(lease.job_id())
    .execute(&mut *tx)
    .await?;
    sqlx::query(
        "UPDATE config_job_admission SET dispatch_target_id = ?, dispatch_audit_id = ?,
         dispatch_window_start_date = ?, dispatch_window_cutoff_at = ? WHERE job_id = ?",
    )
    .bind(input.target_id)
    .bind(attempt)
    .bind(window.start_date.to_string())
    .bind(window.cutoff_utc_ms)
    .bind(lease.job_id())
    .execute(&mut *tx)
    .await?;
    sqlx::query("UPDATE queue_jobs SET state = 'dispatching', updated_at = ? WHERE id = ?")
        .bind(input.utc_ms)
        .bind(lease.job_id())
        .execute(&mut *tx)
        .await?;
    tx.commit().await?;
    Ok(attempt)
}

fn lease_request(owner: &str, now: ClockReading) -> Result<LeaseRequest<'_>, ProbeError> {
    let expiry = now
        .utc_ms
        .checked_add(LEASE_MS)
        .ok_or_else(|| io::Error::other("Invalid lease expiry"))?;
    Ok(LeaseRequest::new(owner, now, expiry)?)
}
