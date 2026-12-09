use std::{collections::HashMap, net::SocketAddr, sync::Arc, time::Duration};

use jiff::Timestamp;
use serde::Deserialize;
use tokio::{
    sync::oneshot,
    task::{Id, JoinSet},
    time::{Instant, MissedTickBehavior, interval, timeout},
};
use zeroize::Zeroizing;

use crate::{
    bootstrap::inventory::{Inventory, PollDevice, PollResult},
    queue::{ClockReading, LeaseRequest, PollAudit, Queue},
    read_contract::{Credential, ExpectedIdentity, ReadError, ReadOutcome, Role, Target},
    recovery::SecretStore,
    tachyon,
};

const MAX_ACTIVE: usize = 4;
const READ_BUDGET: Duration = Duration::from_secs(3);

pub(crate) fn clock() -> ClockReading {
    ClockReading {
        utc_ms: Timestamp::now().as_millisecond(),
        monotonic: std::time::Instant::now(),
    }
}

pub(crate) async fn run(
    queue: Arc<Queue<PollAudit>>,
    store: SecretStore,
    mut shutdown: oneshot::Receiver<()>,
) {
    let inventory = Inventory::new(store.clone());
    let mut tasks = JoinSet::new();
    let mut active = HashMap::new();
    let mut cursor = 0;
    let mut scan = interval(Duration::from_millis(250));
    scan.set_missed_tick_behavior(MissedTickBehavior::Skip);
    let mut prune = interval(Duration::from_secs(5));
    prune.set_missed_tick_behavior(MissedTickBehavior::Skip);
    loop {
        tokio::select! {
            biased;
            _ = &mut shutdown => break,
            Some(result) = tasks.join_next_with_id() => {
                let id = match result {
                    Ok((id, ())) => id,
                    Err(error) => {
                        tracing::error!("poll.task_failed");
                        error.id()
                    }
                };
                active.remove(&id);
            }
            _ = prune.tick() => {
                if queue.prune_polls(clock().utc_ms).await.is_err() {
                    tracing::warn!("poll.prune_failed");
                }
            }
            _ = scan.tick(), if tasks.len() < MAX_ACTIVE => {
                let due = inventory.due_polls(cursor).await;
                if !matches!(shutdown.try_recv(), Err(oneshot::error::TryRecvError::Empty)) {
                    break;
                }
                if let Ok(devices) = due {
                    admit(&mut tasks, &mut active, &queue, &store, devices, &mut cursor);
                } else {
                    tracing::warn!("poll.scan_failed");
                }
            }
        }
    }
    if timeout(Duration::from_secs(4), async {
        while let Some(result) = tasks.join_next().await {
            if result.is_err() {
                tracing::error!("poll.task_failed");
            }
        }
    })
    .await
    .is_err()
    {
        tracing::warn!("poll.drain_deadline");
        tasks.shutdown().await;
    }
}

fn admit(
    tasks: &mut JoinSet<()>,
    active: &mut HashMap<Id, i64>,
    queue: &Arc<Queue<PollAudit>>,
    store: &SecretStore,
    devices: Vec<PollDevice>,
    cursor: &mut i64,
) {
    if devices.is_empty() {
        *cursor = 0;
    }
    for device in devices {
        if tasks.len() == MAX_ACTIVE {
            break;
        }
        *cursor = device.id;
        if active.values().any(|id| *id == device.id) {
            continue;
        }
        let id = device.id;
        let queue = Arc::clone(queue);
        let store = store.clone();
        let task = tasks.spawn(async move {
            if run_poll(&queue, &store, device).await.is_err() {
                tracing::warn!(device_id = id, "poll.storage_failed");
            }
        });
        active.insert(task.id(), id);
    }
}

#[derive(Debug, thiserror::Error)]
enum PollError {
    #[error(transparent)]
    Queue(#[from] crate::queue::QueueError),
    #[error(transparent)]
    Commit(#[from] crate::bootstrap::inventory::PollCommitError),
}

async fn run_poll(
    queue: &Queue<PollAudit>,
    store: &SecretStore,
    device: PollDevice,
) -> Result<(), PollError> {
    let now = clock();
    let request = LeaseRequest::new("status-poller", now, now.utc_ms + 10_000)?;
    let site = device.site_id.to_string();
    let Some(lease) = queue
        .claim_poll(device.id, device.revision, &site, &request, clock)
        .await?
    else {
        return Ok(());
    };
    let result = observe(store, &device).await;
    let verified = matches!(result, PollResult::Verified { .. });
    if Inventory::new(store.clone())
        .record_poll_status(queue, &lease, &device, &result)
        .await?
    {
        tracing::info!(device_id = device.id, verified, "poll.completed");
    }
    Ok(())
}

#[derive(Deserialize)]
struct DeviceCredential {
    username: Zeroizing<String>,
    password: Zeroizing<String>,
}

async fn observe(store: &SecretStore, device: &PollDevice) -> PollResult {
    let Ok(ip) = device.ip.parse() else {
        return PollResult::Failed("invalid_address".into());
    };
    let pin = device.pinned_fingerprint.as_deref().map(TryInto::try_into);
    let Ok(approved_pin) = pin.transpose() else {
        return PollResult::Failed("invalid_pin".into());
    };
    let expected = ExpectedIdentity {
        model: device.model.clone(),
        role: if device.role == "ap" {
            Role::Ap
        } else {
            Role::Cpe
        },
        verified_serial: device.verified_serial.clone(),
    };
    let target = Target {
        address: SocketAddr::new(ip, 443),
        approved_pin,
        expected: &expected,
        deadline: Instant::now() + READ_BUDGET,
    };
    let no_credentials = Credential {
        username: "",
        password: "",
    };
    let first = if approved_pin.is_some() {
        let Ok(secret) = store
            .secret_for_poll(
                &device.secret_id,
                device.secret_version,
                device.pending_secret,
            )
            .await
        else {
            return PollResult::Failed("credential_unavailable".into());
        };
        let Ok(credential) = serde_json::from_slice::<DeviceCredential>(&secret) else {
            return PollResult::Failed("credential_unavailable".into());
        };
        tachyon::poll(
            target,
            &Credential {
                username: &credential.username,
                password: &credential.password,
            },
        )
        .await
    } else {
        tachyon::poll(target, &no_credentials).await
    };
    match first {
        Ok(ReadOutcome::Verified {
            identity,
            observed_at,
        }) => PollResult::Verified {
            identity,
            timestamp: observed_at.as_second(),
        },
        Ok(ReadOutcome::TrustPending(pin)) => PollResult::TrustPending(pin),
        Err(ReadError::CertificateChanged) => {
            let discovery = tachyon::poll(
                Target {
                    approved_pin: None,
                    ..target
                },
                &no_credentials,
            )
            .await;
            let pending = match discovery {
                Ok(ReadOutcome::TrustPending(pin)) => Some(pin),
                _ => None,
            };
            PollResult::CertificateChanged(pending)
        }
        Err(error) => PollResult::Failed(error.to_string()),
    }
}
