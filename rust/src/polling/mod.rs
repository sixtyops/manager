use std::{
    collections::{HashMap, VecDeque},
    future::Future,
    net::SocketAddr,
    sync::Arc,
    time::Duration,
};

use jiff::Timestamp;
use serde::Deserialize;
use tokio::{
    sync::{RwLock, watch},
    task::{Id, JoinSet},
    time::{Instant, MissedTickBehavior, interval, sleep_until, timeout_at},
};
use zeroize::Zeroizing;

use crate::{
    admission::{ClaimWriter, clock},
    bootstrap::inventory::{
        Inventory,
        observation::{ObservationError, PollResult},
        poll_targets::PollDevice,
    },
    queue::{Lease, LeaseRequest, Queue, QueueError, poll::PollClaim},
    read_contract::{Credential, Fingerprint, ReadError, ReadOutcome, Target},
    tachyon,
};

const MAX_POLL_SLOTS: usize = 4;
const READ_BUDGET: Duration = Duration::from_secs(3);
const READBACK_BUDGET: Duration = Duration::from_millis(250);
const DRAIN_BUDGET: Duration = Duration::from_secs(4);

pub(crate) async fn run(
    queue: Arc<Queue<ClaimWriter>>,
    inventory: Inventory,
    gate: Arc<RwLock<()>>,
    mut stop: watch::Receiver<bool>,
) {
    let mut tasks = JoinSet::new();
    let mut active = HashMap::new();
    // A poll holds its slot until it finishes or its readback resolves.
    let mut pending = VecDeque::new();
    let mut cursor = 0;
    let mut scan = interval(Duration::from_millis(250));
    let mut prune = interval(Duration::from_secs(5));
    scan.set_missed_tick_behavior(MissedTickBehavior::Skip);
    prune.set_missed_tick_behavior(MissedTickBehavior::Skip);
    let mut readback = interval(Duration::from_secs(1));
    readback.set_missed_tick_behavior(MissedTickBehavior::Skip);
    let task_stop = stop.clone();
    let maintenance = async {
        loop {
            tokio::select! {
                biased;
                Some(result) = tasks.join_next_with_id() => {
                    let (task, readback) = result.unwrap_or_else(|error| {
                        tracing::error!("poll.task_failed");
                        (error.id(), None)
                    });
                    if let (Some(device), Some(readback)) = (active.remove(&task), readback) {
                        pending.push_back((device, readback));
                    }
                }
                _ = readback.tick(), if !pending.is_empty() => {
                    reconcile_next(&queue, &inventory, &mut pending).await;
                }
                _ = prune.tick() => {
                    if queue.prune_polls(clock()).await.is_err() {
                        tracing::warn!("poll.prune_failed");
                    }
                }
                _ = scan.tick(), if active.len() + pending.len() < MAX_POLL_SLOTS => {
                    let Ok(due) = inventory.due_polls(cursor).await else {
                        tracing::warn!("poll.scan_failed");
                        continue;
                    };
                    for (id, revision, site) in reserve_polls(due, &active, &pending, &mut cursor) {
                        let (queue, inventory, gate) = (queue.clone(), inventory.clone(), gate.clone());
                        let mut stop = task_stop.clone();
                        let task = tasks.spawn(async move {
                            if let Ok(readback) = poll_device(&queue, &inventory, &gate, &mut stop, (id, revision, site)).await {
                                readback
                            } else {
                                tracing::warn!(device_id = id, "poll.storage_failed");
                                None
                            }
                        });
                        active.insert(task.id(), id);
                    }
                }
            }
        }
    };
    tokio::select! {
        biased;
        _ = stop.wait_for(|stopping| *stopping) => {},
        () = maintenance => {},
    }

    drain(tasks, Instant::now() + DRAIN_BUDGET).await;
}

fn reserve_polls(
    mut due: Vec<(i64, i64, i64)>,
    active: &HashMap<Id, i64>,
    pending: &VecDeque<(i64, PollReadback)>,
    cursor: &mut i64,
) -> Vec<(i64, i64, i64)> {
    let mut available = MAX_POLL_SLOTS.saturating_sub(active.len() + pending.len());
    if due.is_empty() {
        *cursor = 0;
    }
    due.retain(|(id, _, _)| {
        if available == 0 {
            return false;
        }
        *cursor = *id;
        if active.values().any(|active_id| active_id == id)
            || pending.iter().any(|(device, _)| device == id)
        {
            return false;
        }
        available -= 1;
        true
    });
    due
}

async fn drain<T: Send + 'static>(mut tasks: JoinSet<T>, deadline: Instant) {
    if timeout_at(deadline, async {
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
        // Dropping the task set aborts pending work. A canceled claim expires in the queue.
    }
}

enum PollReadback {
    Claim { revision: i64, lease: Lease },
    Result { key: String, lease: Lease },
}

async fn reconcile_next(
    queue: &Queue<ClaimWriter>,
    inventory: &Inventory,
    pending: &mut VecDeque<(i64, PollReadback)>,
) {
    let Some((id, readback)) = pending.pop_front() else {
        return;
    };
    let lookup = async {
        match &readback {
            PollReadback::Claim { revision, lease } => {
                if queue.read_poll_claim(id, *revision, lease).await?.is_none() {
                    queue.forget_poll(lease).await;
                }
            }
            PollReadback::Result { key, lease } => {
                if let Some(applied) = inventory.read_poll_commit::<ClaimWriter>(id, key).await? {
                    queue.forget_poll(lease).await;
                    if applied {
                        inventory.publish_poll_observation();
                    }
                }
            }
        }
        Ok::<_, sqlx::Error>(())
    };
    if !matches!(
        tokio::time::timeout(READBACK_BUDGET, lookup).await,
        Ok(Ok(()))
    ) {
        tracing::warn!(device_id = id, "poll.readback_failed");
        pending.push_back((id, readback));
    }
}

async fn poll_device(
    queue: &Queue<ClaimWriter>,
    inventory: &Inventory,
    gate: &RwLock<()>,
    stop: &mut watch::Receiver<bool>,
    (id, revision, site): (i64, i64, i64),
) -> Result<Option<PollReadback>, ObservationError> {
    let (_restore_permit, claim) = tokio::select! {
        biased;
        _ = stop.wait_for(|stopping| *stopping) => return Ok(None),
        claim = async {
            let permit = gate.read().await;
            let now = clock();
            let request = LeaseRequest::new("status-poller", now, now.utc_ms + 10_000)?;
            let lease = queue.try_claim_poll(id, revision, &site.to_string(), &request, clock).await?;
            Ok::<_, QueueError>((permit, lease))
        } => claim?,
    };
    let lease = match claim {
        PollClaim::Ready(lease) => lease,
        PollClaim::Skipped => return Ok(None),
        PollClaim::Unconfirmed(lease, _source) => {
            return Ok(Some(PollReadback::Claim { revision, lease }));
        }
    };
    let deadline = read_deadline(&lease, Instant::now());
    let Ok(device) = timeout_at_read(deadline, inventory.poll_device(id, revision)).await else {
        return Ok(None);
    };
    let Some(device) = device? else {
        return Ok(None);
    };

    let (at, result) = observe(inventory, &device, deadline).await;
    match inventory
        .record_poll_status(queue, &lease, &device.fence(), at, &result, clock)
        .await
    {
        Ok(true) => tracing::info!(
            device_id = id,
            verified = matches!(result, PollResult::Verified(_)),
            "poll.completed"
        ),
        Ok(false) => {}
        Err(ObservationError::UnconfirmedCommit {
            operation_key: key, ..
        }) => {
            return Ok(Some(PollReadback::Result { key, lease }));
        }
        Err(error) => return Err(error),
    }
    Ok(None)
}

fn read_deadline(lease: &Lease, now: Instant) -> Instant {
    now + READ_BUDGET.min(lease.remaining_budget(now.into_std()))
}

async fn timeout_at_read<T>(
    deadline: Instant,
    read: impl Future<Output = T>,
) -> Result<T, ReadError> {
    if Instant::now() >= deadline {
        return Err(ReadError::Deadline);
    }
    tokio::select! {
        biased;
        () = sleep_until(deadline) => Err(ReadError::Deadline),
        result = read => Ok(result),
    }
}

#[derive(Deserialize)]
struct DeviceCredential {
    username: Zeroizing<String>,
    password: Zeroizing<String>,
}

async fn observe(
    inventory: &Inventory,
    device: &PollDevice,
    deadline: Instant,
) -> (i64, PollResult) {
    let result = match read(inventory, device, deadline).await {
        Ok(ReadOutcome::Verified {
            identity,
            observed_at,
        }) => {
            return (observed_at.as_second(), PollResult::Verified(identity));
        }
        Ok(ReadOutcome::TrustPending(pin)) => PollResult::TrustPending(pin),
        Err(ReadError::CertificateChanged) => {
            let pending = match read_target(device, deadline, None, None).await {
                Ok(ReadOutcome::TrustPending(pin)) => Some(pin),
                _ => None,
            };
            PollResult::CertificateChanged(pending)
        }
        Err(error) => PollResult::Failed(error),
    };
    (Timestamp::now().as_second(), result)
}

async fn read(
    inventory: &Inventory,
    device: &PollDevice,
    deadline: Instant,
) -> Result<ReadOutcome, ReadError> {
    let pin = device
        .pinned_fingerprint
        .as_deref()
        .map(TryInto::try_into)
        .transpose()
        .map_err(|_| ReadError::Tls)?;
    let secret = if pin.is_some() {
        let payload = timeout_at_read(deadline, inventory.poll_credential(device))
            .await?
            .map_err(|_| ReadError::Authentication)?;
        Some(serde_json::from_slice(&payload).map_err(|_| ReadError::Authentication)?)
    } else {
        None
    };
    read_target(device, deadline, pin, secret.as_ref()).await
}

async fn read_target(
    device: &PollDevice,
    deadline: Instant,
    approved_pin: Option<Fingerprint>,
    secret: Option<&DeviceCredential>,
) -> Result<ReadOutcome, ReadError> {
    let ip = device.ip.parse().map_err(|_| ReadError::InvalidResponse)?;
    let credential = Credential {
        username: secret.map_or("", |secret| secret.username.as_str()),
        password: secret.map_or("", |secret| secret.password.as_str()),
    };
    let target = Target {
        address: SocketAddr::new(ip, 443),
        approved_pin,
        expected: &device.expected(),
        deadline,
    };
    timeout_at_read(deadline, tachyon::poll(target, &credential)).await?
}

#[cfg(test)]
mod tests;
