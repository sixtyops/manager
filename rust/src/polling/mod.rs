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
    time::{Instant, MissedTickBehavior, interval, interval_at, sleep_until, timeout_at},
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

const DEFAULT_POLL_SLOTS: usize = 48;
#[cfg(test)]
const MAX_POLL_SLOTS: usize = 4;
const READ_BUDGET: Duration = Duration::from_secs(15);
const POLL_LEASE_MILLIS: i64 = 20_000;
const POLL_COMMIT_MARGIN: Duration = Duration::from_secs(5);
const POLL_LEASE_BUDGET: Duration = READ_BUDGET.saturating_add(POLL_COMMIT_MARGIN);
const READBACK_BUDGET: Duration = Duration::from_millis(250);
const DRAIN_BUDGET: Duration = Duration::from_secs(2);

const STALE_AFTER: Duration = Duration::from_hours(6);
const STALE_REPEAT: Duration = Duration::from_hours(1);
const STALE_CHECK_INTERVAL: Duration = Duration::from_mins(1);
const STALE_COUNT_BUDGET: Duration = Duration::from_secs(1);

#[derive(Default)]
struct PollStaleness {
    period_start: Option<Instant>,
    last_alert: Option<Instant>,
}

impl PollStaleness {
    fn succeeded(&mut self, now: Instant) {
        if let Some(start) = &mut self.period_start {
            *start = now;
            self.last_alert = None;
        }
    }

    fn report(&mut self, now: Instant, target_count: i64) -> bool {
        if target_count == 0 {
            *self = Self::default();
            return false;
        }
        let elapsed = now.duration_since(*self.period_start.get_or_insert(now));
        if elapsed < STALE_AFTER
            || self
                .last_alert
                .is_some_and(|last| now.duration_since(last) < STALE_REPEAT)
        {
            return false;
        }
        let hours = elapsed.as_secs() / 3_600;
        tracing::error!(name: "poll.stale", hours, target_count, "poll.stale");
        self.last_alert = Some(now);
        true
    }
}

pub(crate) async fn run(
    queue: Arc<Queue<ClaimWriter>>,
    inventory: Inventory,
    gate: Arc<RwLock<()>>,
    mut stop: watch::Receiver<bool>,
) {
    let poll_slots = tokio::select! {
        biased;
        _ = stop.wait_for(|stopping| *stopping) => return,
        value = inventory.poller_concurrency() => value.unwrap_or(DEFAULT_POLL_SLOTS),
    };
    let mut tasks = JoinSet::new();
    let mut active = HashMap::new();
    // A poll holds its slot until it finishes or its readback resolves.
    let mut pending: VecDeque<(i64, PollKind, PollReadback)> = VecDeque::new();
    let mut cursor = 0;
    let mut scan = interval(Duration::from_millis(250));
    let mut prune = interval(Duration::from_secs(5));
    scan.set_missed_tick_behavior(MissedTickBehavior::Skip);
    prune.set_missed_tick_behavior(MissedTickBehavior::Skip);
    let mut readback = interval(Duration::from_secs(1));
    readback.set_missed_tick_behavior(MissedTickBehavior::Skip);
    let mut stale_tick = interval_at(Instant::now() + STALE_CHECK_INTERVAL, STALE_CHECK_INTERVAL);
    stale_tick.set_missed_tick_behavior(MissedTickBehavior::Skip);
    let mut staleness = PollStaleness::default();
    let task_stop = stop.clone();
    let maintenance = async {
        loop {
            tokio::select! {
                biased;
                Some(result) = tasks.join_next_with_id() => {
                    let (task, outcome) = result.unwrap_or_else(|error| {
                        tracing::error!("poll.task_failed");
                        (error.id(), PollOutcome::Unverified)
                    });
                    if let Some((device, kind)) = active.remove(&task) {
                        match outcome {
                            PollOutcome::Verified => staleness.succeeded(Instant::now()),
                            PollOutcome::Readback(readback) => pending.push_back((device, kind, readback)),
                            PollOutcome::Unverified => {}
                        }
                    }
                }
                _ = readback.tick(), if !pending.is_empty() => {
                    if reconcile_next(&queue, &inventory, &mut pending).await {
                        staleness.succeeded(Instant::now());
                    }
                }
                _ = stale_tick.tick() => {
                    if let Ok(Ok(target_count)) = tokio::time::timeout(
                        STALE_COUNT_BUDGET, inventory.pollable_target_count(),
                    ).await
                    {
                        staleness.report(Instant::now(), target_count);
                    }
                }
                _ = prune.tick() => {
                    if queue.prune_polls(clock()).await.is_err() {
                        tracing::warn!("poll.prune_failed");
                    }
                }
                _ = scan.tick(), if active.len() + pending.len() < poll_slots => {
                    let Ok(due) = inventory.due_polls(cursor).await else {
                        tracing::warn!("poll.scan_failed");
                        continue;
                    };
                    for (id, revision, site, first_contact) in reserve_polls(due, &active, &pending, &mut cursor, poll_slots) {
                        let (queue, inventory, gate) = (queue.clone(), inventory.clone(), gate.clone());
                        let mut stop = task_stop.clone();
                        let task = tasks.spawn(async move {
                            let _kind = if first_contact { PollKind::FirstContact } else { PollKind::Health };
                            let kind = if first_contact { PollKind::FirstContact } else { PollKind::Health };
                            if let Ok(readback) = poll_device(&queue, &inventory, &gate, &mut stop, (id, revision, site), kind).await {
                                readback
                            } else {
                                tracing::warn!(device_id = id, "poll.storage_failed");
                                PollOutcome::Unverified
                            }
                        });
                        active.insert(task.id(), (id, if first_contact { PollKind::FirstContact } else { PollKind::Health }));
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

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum PollKind {
    FirstContact,
    Health,
}

fn reserve_polls(
    mut due: Vec<(i64, i64, i64, bool)>,
    active: &HashMap<Id, (i64, PollKind)>,
    pending: &VecDeque<(i64, PollKind, PollReadback)>,
    cursor: &mut i64,
    slots: usize,
) -> Vec<(i64, i64, i64, bool)> {
    let mut first_active = 0;
    let mut health_active = 0;
    for kind in active
        .values()
        .map(|(_, kind)| kind)
        .chain(pending.iter().map(|(_, kind, _)| kind))
    {
        match kind {
            PollKind::FirstContact => first_active += 1,
            PollKind::Health => health_active += 1,
        }
    }
    let (mut admit_first, mut admit_health) = admit_slots(
        slots,
        first_active,
        health_active,
        due.iter().filter(|item| item.3).count(),
        due.iter().filter(|item| !item.3).count(),
    );
    if due.is_empty() {
        *cursor = 0;
    }
    due.retain(|(id, _, _, first_contact)| {
        *cursor = *id;
        if active.values().any(|(active_id, _)| active_id == id)
            || pending.iter().any(|(device, _, _)| device == id)
        {
            return false;
        }
        let count = if *first_contact {
            &mut admit_first
        } else {
            &mut admit_health
        };
        if *count == 0 {
            return false;
        }
        *count -= 1;
        true
    });
    due
}

fn admit_slots(
    slots: usize,
    first_active: usize,
    health_active: usize,
    due_first: usize,
    due_health: usize,
) -> (usize, usize) {
    let first_limit = slots.div_ceil(3);
    let health_limit = slots.saturating_sub(first_limit);
    let free = slots.saturating_sub(first_active + health_active);
    let first_reserved = first_limit.saturating_sub(first_active).min(due_first);
    let health_reserved = health_limit.saturating_sub(health_active).min(due_health);
    let mut first = first_reserved;
    let mut health = health_reserved;
    let mut spare = free.saturating_sub(first + health);
    if due_first == 0 || first_reserved == 0 && due_health == 0 {
        let borrowed = due_health.saturating_sub(health).min(spare);
        health += borrowed;
        spare -= borrowed;
    }
    if due_health == 0 || health_reserved == 0 && due_first == 0 {
        let borrowed = due_first.saturating_sub(first).min(spare);
        first += borrowed;
    }
    (first, health)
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

enum PollOutcome {
    Unverified,
    Verified,
    Readback(PollReadback),
}

enum PollReadback {
    Claim { revision: i64, lease: Lease },
    Result { key: String, lease: Lease },
}

async fn reconcile_next(
    queue: &Queue<ClaimWriter>,
    inventory: &Inventory,
    pending: &mut VecDeque<(i64, PollKind, PollReadback)>,
) -> bool {
    let Some((id, kind, readback)) = pending.pop_front() else {
        return false;
    };
    let lookup = async {
        match &readback {
            PollReadback::Claim { revision, lease } => {
                if queue.read_poll_claim(id, *revision, lease).await?.is_none() {
                    queue.forget_poll(lease).await;
                }
            }
            PollReadback::Result { key, lease } => {
                if let Some(commit) = inventory.read_poll_commit::<ClaimWriter>(id, key).await? {
                    queue.forget_poll(lease).await;
                    if commit.applied {
                        inventory.publish_poll_observation();
                    }
                    return Ok(commit.verified);
                }
            }
        }
        Ok::<_, sqlx::Error>(false)
    };
    if let Ok(Ok(verified)) = tokio::time::timeout(READBACK_BUDGET, lookup).await {
        verified
    } else {
        tracing::warn!(device_id = id, "poll.readback_failed");
        pending.push_back((id, kind, readback));
        false
    }
}

async fn poll_device(
    queue: &Queue<ClaimWriter>,
    inventory: &Inventory,
    gate: &RwLock<()>,
    stop: &mut watch::Receiver<bool>,
    (id, revision, site): (i64, i64, i64),
    kind: PollKind,
) -> Result<PollOutcome, ObservationError> {
    tracing::trace!(device_id = id, poll_kind = ?kind, "poll.claim");
    let (_restore_permit, claim) = tokio::select! {
        biased;
        _ = stop.wait_for(|stopping| *stopping) => return Ok(PollOutcome::Unverified),
        claim = async {
            let permit = gate.read().await;
            let now = clock();
            let lease_ms = i64::try_from(POLL_LEASE_BUDGET.as_millis()).unwrap_or(POLL_LEASE_MILLIS);
            let request = LeaseRequest::new("status-poller", now, now.utc_ms + lease_ms)?;
            let lease = queue.try_claim_poll(id, revision, &site.to_string(), &request, clock).await?;
            Ok::<_, QueueError>((permit, lease))
        } => claim?,
    };
    let lease = match claim {
        PollClaim::Ready(lease) => lease,
        PollClaim::Skipped => return Ok(PollOutcome::Unverified),
        PollClaim::Unconfirmed(lease, _source) => {
            return Ok(PollOutcome::Readback(PollReadback::Claim {
                revision,
                lease,
            }));
        }
    };
    let deadline = read_deadline(&lease, Instant::now());
    let device = tokio::select! {
        biased;
        _ = stop.wait_for(|stopping| *stopping) => return Ok(PollOutcome::Unverified),
        device = timeout_at_read(deadline, inventory.poll_device(id, revision)) => device,
    };
    let Ok(device) = device else {
        return Ok(PollOutcome::Unverified);
    };
    let Some(device) = device? else {
        return Ok(PollOutcome::Unverified);
    };

    let (at, result) = tokio::select! {
        biased;
        _ = stop.wait_for(|stopping| *stopping) => return Ok(PollOutcome::Unverified),
        observed = observe(inventory, &device, deadline) => observed,
    };
    match inventory
        .record_poll_status(queue, &lease, &device.fence(), at, &result, clock)
        .await
    {
        Ok(commit) => {
            if commit.applied {
                tracing::info!(device_id = id, verified = commit.verified, "poll.completed");
            }
            Ok(if commit.verified {
                PollOutcome::Verified
            } else {
                PollOutcome::Unverified
            })
        }
        Err(ObservationError::UnconfirmedCommit {
            operation_key: key, ..
        }) => Ok(PollOutcome::Readback(PollReadback::Result { key, lease })),
        Err(error) => Err(error),
    }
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
