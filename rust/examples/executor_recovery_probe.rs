//! Run one configuration executor step against a loopback fake.

use std::{
    future::pending,
    io,
    net::SocketAddr,
    num::NonZeroUsize,
    path::PathBuf,
    sync::atomic::{AtomicI64, Ordering::Relaxed},
    time::{Duration, Instant},
};

use jiff::{civil::Weekday, tz::TimeZone};
use reqwest::{Client, redirect::Policy};
use serde::Deserialize;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use sixtyops_manager::queue::{
    AttemptOutcome, ClaimWriter, ClockReading, DispatchFence, DispatchPermit, LeaseRequest, Queue,
    QueueError, ScheduledClaim,
    windows::{ScheduleZone, WindowSettings},
};
use sqlx::sqlite::{SqliteConnectOptions, SqlitePoolOptions};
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

    async fn write(&self, permit: DispatchPermit) -> bool {
        self.client
            .post(self.path(permit.target_id(), permit.attempt_id()))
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

async fn run(input: Input, ready: oneshot::Sender<()>) -> Result<Value, ProbeError> {
    let fake = Fake::new(input.fake)?;
    let pool = SqlitePoolOptions::new()
        .max_connections(1)
        .connect_with(
            SqliteConnectOptions::new()
                .filename(input.database)
                .busy_timeout(Duration::from_secs(5)),
        )
        .await?;
    let wall = AtomicI64::new(input.utc_ms);
    let clock = || ClockReading {
        utc_ms: wall.load(Relaxed),
        monotonic: Instant::now(),
    };
    let queue = Queue::new(pool, ClaimWriter, clock).await?;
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
    let mut blocked = None;
    let lease = match queue
        .claim_scheduled(&input.site_id, input.job_id, &request, clock, &settings)
        .await?
    {
        ScheduledClaim::Ready { lease, .. } => {
            let digest = Sha256::digest(
                json!({"changes": {"ntp": DESIRED_NTP}, "device_id": input.target_id.to_string()})
                    .to_string(),
            );
            let fence = DispatchFence {
                ap_id: input.target_id,
                intent_digest: &digest,
                restore_epoch: queue.restore_epoch().await?,
            };
            let dispatch = queue
                .dispatch_config(&lease, input.target_id, &fence, clock, async |permit| {
                    let (acknowledged, held) = tokio::join!(
                        biased;
                        fake.write(permit),
                        async {
                            if !matches!(input.fault, Fault::JumpWhilePending) {
                                return None;
                            }
                            wall.fetch_add(86_400_000, Relaxed);
                            let second = lease_request("jump-claim", clock()).ok()?;
                            Some(matches!(
                                queue.claim(&input.site_id, &second, clock).await,
                                Ok(None)
                            ))
                        }
                    );
                    blocked = held;
                    acknowledged
                })
                .await;
            let acknowledged = match dispatch {
                Err(QueueError::TransitionRejected) => return Ok(json!({"state": "denied"})),
                result => result?,
            };
            if matches!(input.fault, Fault::CrashAfterDispatch) {
                std::process::exit(75);
            }
            if !acknowledged {
                return Ok(json!({"state": "pending", "blocked": blocked}));
            }
            lease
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
        "blocked": blocked,
    }))
}

fn lease_request(owner: &str, now: ClockReading) -> Result<LeaseRequest<'_>, ProbeError> {
    let expiry = now
        .utc_ms
        .checked_add(LEASE_MS)
        .ok_or_else(|| io::Error::other("Invalid lease expiry"))?;
    Ok(LeaseRequest::new(owner, now, expiry)?)
}
