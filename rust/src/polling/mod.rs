use std::{
    collections::{HashMap, VecDeque},
    future::Future,
    net::{IpAddr, SocketAddr},
    pin::Pin,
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
    read_contract::{AssociatedPeer, Credential, Fingerprint, ReadError, ReadOutcome, Target},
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

#[cfg(feature = "bench")]
#[allow(dead_code)]
pub(crate) async fn bench_poll_ap_once(
    queue: &Queue<ClaimWriter>,
    inventory: &Inventory,
    gate: &RwLock<()>,
    ap_id: i64,
    cpe_mac: &str,
) -> Result<(Option<String>, Option<String>, &'static str), ObservationError> {
    let due = inventory.due_polls(0).await?;
    let Some((id, revision, site, _)) = due.into_iter().find(|(id, ..)| *id == ap_id) else {
        return Ok((None, None, "not_due"));
    };
    let (_stop, mut stop_rx) = watch::channel(false);
    let outcome = poll_device(
        queue,
        inventory,
        gate,
        &mut stop_rx,
        (id, revision, site),
        PollKind::Health,
    )
    .await?;
    let peers = match outcome {
        PollOutcome::Verified(peers) => peers,
        PollOutcome::Unverified => return Ok((None, None, "not_verified:unverified")),
        PollOutcome::Readback(_) => return Ok((None, None, "not_verified:readback")),
    };
    let Some(peers) = peers else {
        return Ok((None, None, "peers_none"));
    };
    if peers.is_empty() {
        return Ok((None, None, "peers_empty"));
    }
    let peer = peers
        .iter()
        .find(|peer| normalize_mac(&peer.mac).as_deref() == normalize_mac(cpe_mac).as_deref());
    let relation = peers.first().map(|peer| mac_relation(cpe_mac, &peer.mac));
    let address = peer
        .and_then(|peer| peer.ipv4.clone())
        .filter(|address| address.parse::<IpAddr>().is_ok());
    Ok((
        address,
        relation,
        if peer.is_some() {
            "peer_found"
        } else {
            "peer_not_found"
        },
    ))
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
                    if let Some(device) = active.remove(&task) {
                        match outcome {
                            PollOutcome::Verified(_) => staleness.succeeded(Instant::now()),
                            PollOutcome::Readback(readback) => pending.push_back((device, readback)),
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

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum PollKind {
    FirstContact,
    Health,
}

fn reserve_polls(
    mut due: Vec<(i64, i64, i64, bool)>,
    active: &HashMap<Id, i64>,
    pending: &VecDeque<(i64, PollReadback)>,
    cursor: &mut i64,
    slots: usize,
) -> Vec<(i64, i64, i64, bool)> {
    let mut available = slots.saturating_sub(active.len() + pending.len());
    if due.is_empty() {
        *cursor = 0;
    }
    due.retain(|(id, _, _, _)| {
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

enum PollOutcome {
    Unverified,
    Verified(Option<Vec<AssociatedPeer>>),
    Readback(PollReadback),
}

enum PollReadback {
    Claim { revision: i64, lease: Lease },
    Result { key: String, lease: Lease },
}

async fn reconcile_next(
    queue: &Queue<ClaimWriter>,
    inventory: &Inventory,
    pending: &mut VecDeque<(i64, PollReadback)>,
) -> bool {
    let Some((id, readback)) = pending.pop_front() else {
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
        pending.push_back((id, readback));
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
    let peers = match &result {
        PollResult::Verified(identity) if device.is_ap() => identity.peers.clone(),
        _ => None,
    };
    match inventory
        .record_poll_status(queue, &lease, &device.fence(), at, &result, clock)
        .await
    {
        Ok(commit) => {
            if commit.applied
                && commit.verified
                && let Some(peers) = peers.as_deref()
            {
                reconcile_ap_peers(
                    inventory,
                    &device,
                    peers,
                    deadline,
                    |target, deadline| async move { read(inventory, &target, deadline).await },
                )
                .await?;
            }
            if commit.applied {
                tracing::info!(device_id = id, verified = commit.verified, "poll.completed");
            }
            Ok(if commit.verified {
                PollOutcome::Verified(peers)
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

async fn reconcile_ap_peers<F, Fut>(
    inventory: &Inventory,
    ap: &PollDevice,
    peers: &[AssociatedPeer],
    deadline: Instant,
    mut read_peer: F,
) -> Result<(), ObservationError>
where
    F: FnMut(PollDevice, Instant) -> Fut,
    Fut: Future<Output = Result<ReadOutcome, ReadError>>,
{
    #[cfg(feature = "bench")]
    let mut skipped = HashMap::<String, usize>::new();
    #[cfg(feature = "bench")]
    let mut details = Vec::<String>::new();
    #[cfg(feature = "bench")]
    let mut record = |reason: &str| *skipped.entry(reason.to_owned()).or_default() += 1;
    let mut peer_counts = HashMap::new();
    for peer in peers {
        if let Some(mac) = normalize_mac(&peer.mac) {
            *peer_counts.entry(mac).or_insert(0_usize) += 1;
        }
    }
    for peer in peers {
        let Some(address) = peer
            .ipv4
            .as_deref()
            .and_then(|value| value.parse::<IpAddr>().ok())
        else {
            #[cfg(feature = "bench")]
            record("no_ipv4");
            continue;
        };
        let Some(mac) = normalize_mac(&peer.mac) else {
            #[cfg(feature = "bench")]
            record("bad_mac");
            continue;
        };
        if peer_counts.get(&mac) != Some(&1) {
            #[cfg(feature = "bench")]
            record("duplicate_mac");
            continue;
        }
        let candidates = inventory.cpe_candidates_by_radio_mac(&mac).await?;
        let [candidate] = candidates.as_slice() else {
            #[cfg(feature = "bench")]
            {
                record("candidate_count");
                details.push(format!("candidate_count={}", candidates.len()));
            }
            continue;
        };
        let Some(serial) = candidate.verified_serial.as_deref() else {
            #[cfg(feature = "bench")]
            record("no_verified_serial");
            continue;
        };
        let candidate = (*candidate).clone();
        if !inventory
            .destination_is_available(&address.to_string(), candidate.id)
            .await?
        {
            #[cfg(feature = "bench")]
            record("destination_unavailable");
            continue;
        }
        let target = candidate.at_ip(address.to_string());
        let read_result = read_peer(target, deadline).await;
        let Ok(ReadOutcome::Verified {
            identity,
            observed_at: cpe_observed_at,
        }) = read_result
        else {
            #[cfg(feature = "bench")]
            {
                let kind = match read_result {
                    Err(error) => error.to_string(),
                    Ok(ReadOutcome::TrustPending(_)) => "trust_pending".to_owned(),
                    Ok(ReadOutcome::Verified { .. }) => unreachable!(),
                };
                details.push(format!("read_peer_error_kind={kind}"));
                record("read_peer");
            }
            continue;
        };
        if !identity_confirms_peer(&identity, serial, &mac) {
            #[cfg(feature = "bench")]
            {
                record("identity_confirms_peer");
                let serial_matches = identity.serial == serial;
                let mac_relation = identity
                    .interface_macs
                    .iter()
                    .map(|value| mac_relation(value, &mac))
                    .find(|relation| relation == "equal_after_normalize")
                    .unwrap_or_else(|| {
                        identity.interface_macs.first().map_or_else(
                            || "different".to_owned(),
                            |value| mac_relation(value, &mac),
                        )
                    });
                details.push(format!(
                    "identity_serial={} identity_mac={mac_relation}",
                    if serial_matches {
                        "matched"
                    } else {
                        "different"
                    }
                ));
            }
            continue;
        }
        inventory
            .commit_cpe_move(
                &ap.fence(),
                &candidate.fence(),
                serial,
                &mac,
                address,
                cpe_observed_at.as_second(),
            )
            .await?;
    }
    #[cfg(feature = "bench")]
    {
        drop(record);
        for (reason, count) in skipped {
            println!("rust-peer-poll: skip_reason={reason} count={count}");
        }
        for detail in details {
            println!("rust-peer-poll: diagnostic {detail}");
        }
    }
    Ok(())
}

#[cfg(feature = "bench")]
fn mac_relation(actual: &str, expected: &str) -> String {
    let normalize = |raw: &str| {
        raw.chars()
            .filter(|ch| ch.is_ascii_hexdigit())
            .map(|ch| ch.to_ascii_lowercase())
            .collect::<String>()
    };
    let left = normalize(actual);
    let right = normalize(expected);
    if left.len() == 12 && left == right {
        return "equal_after_normalize".to_owned();
    }
    if left.len() == 12
        && right.len() == 12
        && left[..10] == right[..10]
        && let (Ok(a), Ok(b)) = (
            u8::from_str_radix(&left[10..], 16),
            u8::from_str_radix(&right[10..], 16),
        )
    {
        let offset = i16::from(b) - i16::from(a);
        if offset != 0 {
            return format!("last_octet_offset={offset}");
        }
    }
    "different".to_owned()
}

#[cfg(all(test, feature = "bench"))]
#[test]
fn bench_mac_relation_redacts_values_and_classifies_normalized_addresses() {
    assert_eq!(
        mac_relation("AA:BB:CC:DD:EE:10", "aa-bb-cc-dd-ee-10"),
        "equal_after_normalize"
    );
    assert_eq!(
        mac_relation("aa:bb:cc:dd:ee:10", "aa:bb:cc:dd:ee:17"),
        "last_octet_offset=7"
    );
    assert_eq!(
        mac_relation("aa:bb:cc:dd:ee:10", "00:11:22:33:44:55"),
        "different"
    );
}

fn normalize_mac(raw: &str) -> Option<String> {
    let octets = raw.split(':').collect::<Vec<_>>();
    (octets.len() == 6
        && octets
            .iter()
            .all(|octet| octet.len() == 2 && octet.bytes().all(|byte| byte.is_ascii_hexdigit())))
    .then(|| raw.to_ascii_lowercase())
}

fn identity_confirms_peer(
    identity: &crate::read_contract::Identity,
    serial: &str,
    mac: &str,
) -> bool {
    identity.serial == serial
        && identity
            .interface_macs
            .iter()
            .any(|value| normalize_mac(value).as_deref() == Some(mac))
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
