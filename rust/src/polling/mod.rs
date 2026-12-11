use std::{
    collections::{HashMap, VecDeque},
    future::Future,
    net::SocketAddr,
    pin::Pin,
    sync::{
        Arc, Mutex, OnceLock,
        atomic::{AtomicU64, Ordering},
    },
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
const FIRST_CONTACT_SLOTS: usize = 16;
#[cfg(test)]
const MAX_POLL_SLOTS: usize = 4;
const READ_BUDGET: Duration = Duration::from_secs(15);
const POLL_LEASE_MILLIS: i64 = 20_000;
const POLL_COMMIT_MARGIN: Duration = Duration::from_secs(5);
const POLL_LEASE_BUDGET: Duration = READ_BUDGET.saturating_add(POLL_COMMIT_MARGIN);
const READBACK_BUDGET: Duration = Duration::from_millis(250);
const DRAIN_BUDGET: Duration = Duration::from_secs(2);

type PollFn = Arc<
    dyn Fn(
            Arc<Queue<ClaimWriter>>,
            Inventory,
            Arc<RwLock<()>>,
            watch::Receiver<bool>,
            (i64, i64, i64),
            PollKind,
        ) -> Pin<Box<dyn Future<Output = Result<PollOutcome, ObservationError>> + Send>>
        + Send
        + Sync,
>;

const STALE_AFTER: Duration = Duration::from_hours(6);
const STALE_REPEAT: Duration = Duration::from_hours(1);
const STALE_CHECK_INTERVAL: Duration = Duration::from_mins(1);
const STALE_COUNT_BUDGET: Duration = Duration::from_secs(1);
static FIRST_CONTACT_SITE_LEASE_BLOCKS: AtomicU64 = AtomicU64::new(0);
static LOAD_TIMING_ENABLED: OnceLock<bool> = OnceLock::new();
static FIRST_CONTACT_SITE_LEASE_WAITS: OnceLock<Mutex<HashMap<i64, Instant>>> = OnceLock::new();

fn load_timing_enabled() -> bool {
    *LOAD_TIMING_ENABLED.get_or_init(|| std::env::var_os("MANAGER_LOAD_TIMINGS").is_some())
}

fn first_contact_site_lease_waits() -> &'static Mutex<HashMap<i64, Instant>> {
    FIRST_CONTACT_SITE_LEASE_WAITS.get_or_init(|| Mutex::new(HashMap::new()))
}

fn report_site_lease_granted(kind: PollKind, id: i64) {
    if kind != PollKind::FirstContact || !load_timing_enabled() {
        return;
    }
    let waited = first_contact_site_lease_waits()
        .lock()
        .ok()
        .and_then(|mut waits| waits.remove(&id))
        .map(|started| started.elapsed());
    if let Some(waited) = waited {
        tracing::info!(
            device_id = id,
            site_lease_wait_ms = waited.as_secs_f64() * 1_000.0,
            "load.site_lease_timing"
        );
    }
}

fn record_site_lease_blocked(kind: PollKind, id: i64) {
    if kind != PollKind::FirstContact || !load_timing_enabled() {
        return;
    }
    FIRST_CONTACT_SITE_LEASE_BLOCKS.fetch_add(1, Ordering::Relaxed);
    if let Ok(mut waits) = first_contact_site_lease_waits().lock() {
        waits.entry(id).or_insert_with(Instant::now);
    }
}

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
    stop: watch::Receiver<bool>,
) {
    let poll_fn: PollFn = Arc::new(|queue, inventory, gate, mut stop, ids, kind| {
        Box::pin(async move { poll_device(&queue, &inventory, &gate, &mut stop, ids, kind).await })
    });
    run_with_poll(queue, inventory, gate, stop, poll_fn).await;
}

async fn run_with_poll(
    queue: Arc<Queue<ClaimWriter>>,
    inventory: Inventory,
    gate: Arc<RwLock<()>>,
    mut stop: watch::Receiver<bool>,
    poll_fn: PollFn,
) {
    let poll_slots = tokio::select! {
        biased;
        _ = stop.wait_for(|stopping| *stopping) => return,
        value = inventory.poller_concurrency() => value.unwrap_or(DEFAULT_POLL_SLOTS),
    };
    let mut tasks = JoinSet::new();
    let mut active: HashMap<Id, ActivePoll> = HashMap::new();
    // A poll holds its slot until it finishes or its readback resolves.
    let mut pending = VecDeque::new();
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
    let mut contention_report = interval_at(
        Instant::now() + Duration::from_secs(10),
        Duration::from_secs(10),
    );
    contention_report.set_missed_tick_behavior(MissedTickBehavior::Skip);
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
                    if let Some(device) = active.remove(&task) {
                        tracing::trace!(device_id = device.id, site_id = device.site, poll_kind = ?device.kind, "poll.slot_cleared");
                        let retry_after_contention = matches!(&outcome, PollOutcome::SiteBusy);
                        match outcome {
                            PollOutcome::Verified => staleness.succeeded(Instant::now()),
                            PollOutcome::Readback(readback) => pending.push_back(PendingPoll { device, readback }),
                            PollOutcome::SiteBusy | PollOutcome::Unverified => {}
                        }
                        if !retry_after_contention {
                            scan.reset_at(Instant::now());
                        }
                    }
                }
                _ = readback.tick(), if !pending.is_empty() => {
                    if reconcile_next(&queue, &inventory, &mut pending).await {
                        staleness.succeeded(Instant::now());
                    }
                    if pending.len() < poll_slots { scan.reset_at(Instant::now()); }
                }
                _ = stale_tick.tick() => {
                    if let Ok(Ok(target_count)) = tokio::time::timeout(
                        STALE_COUNT_BUDGET, inventory.pollable_target_count(),
                    ).await
                    {
                        staleness.report(Instant::now(), target_count);
                    }
                }
                _ = contention_report.tick(), if load_timing_enabled() => {
                    let blocked = FIRST_CONTACT_SITE_LEASE_BLOCKS.swap(0, Ordering::Relaxed);
                    tracing::info!(first_contact_site_lease_blocks_10s = blocked, "load.poll_contention");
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
                        let (queue, inventory, gate, poll_fn) = (queue.clone(), inventory.clone(), gate.clone(), poll_fn.clone());
                        let stop = task_stop.clone();
                        let task = tasks.spawn(async move {
                            let kind = if first_contact { PollKind::FirstContact } else { PollKind::Health };
                            if let Ok(readback) = poll_fn(queue, inventory, gate, stop, (id, revision, site), kind).await {
                                readback
                            } else {
                                tracing::warn!(device_id = id, "poll.storage_failed");
                                PollOutcome::Unverified
                            }
                        });
                        active.insert(task.id(), ActivePoll { id, site, kind: poll_kind(first_contact) });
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

#[derive(Clone, Copy)]
struct ActivePoll {
    id: i64,
    site: i64,
    kind: PollKind,
}

struct PendingPoll {
    device: ActivePoll,
    readback: PollReadback,
}

fn poll_kind(first_contact: bool) -> PollKind {
    if first_contact {
        PollKind::FirstContact
    } else {
        PollKind::Health
    }
}

fn reserve_polls(
    mut due: Vec<(i64, i64, i64, bool)>,
    active: &HashMap<Id, ActivePoll>,
    pending: &VecDeque<PendingPoll>,
    cursor: &mut i64,
    slots: usize,
) -> Vec<(i64, i64, i64, bool)> {
    let mut available = slots.saturating_sub(active.len() + pending.len());
    if due.is_empty() {
        *cursor = 0;
    }
    let first_limit = FIRST_CONTACT_SLOTS.min(slots.saturating_sub(1));
    let health_limit = slots.saturating_sub(first_limit);
    let count_kind = |kind| {
        active.values().filter(|poll| poll.kind == kind).count()
            + pending
                .iter()
                .filter(|poll| poll.device.kind == kind)
                .count()
    };
    let mut first_available = first_limit.saturating_sub(count_kind(PollKind::FirstContact));
    let mut health_available = health_limit.saturating_sub(count_kind(PollKind::Health));
    let is_in_flight = |id: &i64| {
        active.values().any(|poll| poll.id == *id)
            || pending.iter().any(|poll| poll.device.id == *id)
    };
    let mut selected = Vec::new();
    let mut deferred = Vec::new();
    for item @ (id, _, site, first_contact) in due.drain(..) {
        if available == 0 {
            break;
        }
        if is_in_flight(&id) {
            continue;
        }
        let capacity = if first_contact {
            &mut first_available
        } else {
            &mut health_available
        };
        if *capacity > 0 {
            *capacity -= 1;
            available -= 1;
            *cursor = site;
            selected.push(item);
        } else {
            deferred.push(item);
        }
    }
    for item @ (_, _, site, first_contact) in deferred {
        if available == 0 {
            break;
        }
        // Health polls must stay within their own cap. Only first-contact
        // polls may borrow unused health capacity.
        if !first_contact {
            continue;
        }
        let borrowed = &mut health_available;
        if *borrowed > 0 {
            *borrowed -= 1;
            available -= 1;
            *cursor = site;
            selected.push(item);
        }
    }
    selected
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
    SiteBusy,
    Readback(PollReadback),
}

enum PollReadback {
    Claim { revision: i64, lease: Lease },
    Result { key: String, lease: Lease },
}

async fn reconcile_next(
    queue: &Queue<ClaimWriter>,
    inventory: &Inventory,
    pending: &mut VecDeque<PendingPoll>,
) -> bool {
    let Some(PendingPoll { device, readback }) = pending.pop_front() else {
        return false;
    };
    let id = device.id;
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
        pending.push_back(PendingPoll { device, readback });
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
        PollClaim::Ready(lease) => {
            report_site_lease_granted(kind, id);
            lease
        }
        PollClaim::Skipped => return Ok(PollOutcome::Unverified),
        PollClaim::SiteBusy => {
            record_site_lease_blocked(kind, id);
            return Ok(PollOutcome::SiteBusy);
        }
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

    let first_contact = kind == PollKind::FirstContact;
    let read_started = Instant::now();
    let (at, result) = tokio::select! {
        biased;
        _ = stop.wait_for(|stopping| *stopping) => return Ok(PollOutcome::Unverified),
        observed = observe(inventory, &device, deadline) => observed,
    };
    let read_elapsed = read_started.elapsed();
    let status_started = Instant::now();
    let status_result = inventory
        .record_poll_status(queue, &lease, &device.fence(), at, &result, clock)
        .await;
    if first_contact && load_timing_enabled() {
        let outcome = match &result {
            PollResult::Verified(_) => "verified",
            PollResult::TrustPending(_) => "trust_pending",
            PollResult::CertificateChanged(_) => "certificate_changed",
            PollResult::Failed(_) => "failed",
        };
        tracing::info!(
            device_id = id,
            connect_tls_ms = read_elapsed.as_secs_f64() * 1_000.0,
            poll_status_transaction_ms = status_started.elapsed().as_secs_f64() * 1_000.0,
            outcome,
            "load.first_contact_timing"
        );
    }
    match status_result {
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
