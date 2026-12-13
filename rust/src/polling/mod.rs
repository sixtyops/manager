use std::{
    collections::{HashMap, VecDeque},
    future::Future,
    net::{IpAddr, SocketAddr},
    pin::Pin,
    sync::{
        Arc, Mutex, OnceLock,
        atomic::{AtomicU64, Ordering},
    },
    time::Duration,
};

use jiff::Timestamp;
use serde::Deserialize;
#[cfg(test)]
use tokio::task::JoinSet;
use tokio::{
    sync::{RwLock, watch},
    time::{Instant, sleep_until},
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
    read_contract::{
        AssociatedPeer, Credential, DiscoveredIdentity, Fingerprint, ReadError, ReadOutcome,
        Target, tls::HTTPS_PORT,
    },
};
mod ap_locator;
mod cpe_onboarding;
mod cycle;
#[cfg(test)]
mod discovery_tests;
mod peers;
mod vendors;
use cycle::{PollKind, run_with_poll};
#[cfg(test)]
use cycle::{drain, reserve_polls};
#[cfg(test)]
use peers::identity_confirms_peer;
#[cfg(feature = "bench")]
use peers::mac_relation;
#[cfg(feature = "bench")]
use peers::normalize_mac;
#[cfg(test)]
use peers::reconcile_ap_peers;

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

fn is_unicast_peer_address(address: IpAddr) -> bool {
    match address {
        IpAddr::V4(address) => {
            !address.is_loopback()
                && !address.is_unspecified()
                && !address.is_multicast()
                && !address.is_broadcast()
        }
        IpAddr::V6(address) => {
            !address.is_loopback() && !address.is_unspecified() && !address.is_multicast()
        }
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

#[cfg(feature = "bench")]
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
        PollOutcome::Unverified(reason) => return Ok((None, None, reason)),
        PollOutcome::SiteBusy => return Ok((None, None, "site_busy")),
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

enum PollOutcome {
    Unverified(&'static str),
    Verified(Option<Vec<AssociatedPeer>>),
    SiteBusy,
    Readback(PollReadback),
}

impl PollOutcome {
    fn inspect_payload(&self) {
        match self {
            Self::Unverified(reason) => {
                let _ = reason;
            }
            Self::Verified(peers) => {
                let _ = peers;
            }
            Self::SiteBusy | Self::Readback(_) => {}
        }
    }
}

fn observe_reason(result: &PollResult, commit_verified: bool) -> &'static str {
    match result {
        PollResult::Verified { .. } => {
            if commit_verified {
                "observe:verified:verified"
            } else {
                "observe:verified:commit_not_verified"
            }
        }
        PollResult::TrustPending(_) => "observe:trust_pending:trust_pending",
        PollResult::CertificateChanged(_) => "observe:certificate_changed:certificate_changed",
        PollResult::Failed(error) => match error {
            ReadError::Deadline => "observe:failed:deadline",
            ReadError::Transport => "observe:failed:transport",
            ReadError::HttpsDisabled => "observe:failed:https_disabled",
            ReadError::Tls => "observe:failed:invalid_tls",
            ReadError::CertificateChanged => "observe:failed:certificate_changed",
            ReadError::Redirect => "observe:failed:redirect",
            ReadError::Authentication => "observe:failed:authentication_failed",
            ReadError::SessionExpired => "observe:failed:session_expired",
            ReadError::InvalidResponse => "observe:failed:invalid_response",
            ReadError::ResponseTooLarge => "observe:failed:response_too_large",
            ReadError::IdentityMismatch => "observe:failed:identity_mismatch",
        },
    }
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
        _ = stop.wait_for(|stopping| *stopping) => return Ok(PollOutcome::Unverified("stop_signal")),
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
        PollClaim::Skipped => return Ok(PollOutcome::Unverified("claim_skipped")),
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
        _ = stop.wait_for(|stopping| *stopping) => return Ok(PollOutcome::Unverified("stop_signal")),
        device = timeout_at_read(deadline, inventory.poll_device(id, revision)) => device,
    };
    let Ok(device) = device else {
        return Ok(PollOutcome::Unverified("read_timeout"));
    };
    let Some(device) = device? else {
        return Ok(PollOutcome::Unverified("device_missing"));
    };

    let first_contact = kind == PollKind::FirstContact;
    let read_started = Instant::now();
    let (at, result) = tokio::select! {
        biased;
        _ = stop.wait_for(|stopping| *stopping) => return Ok(PollOutcome::Unverified("stop_signal")),
        observed = observe(inventory, &device, deadline) => observed,
    };
    let read_elapsed = read_started.elapsed();
    let peers = match &result {
        PollResult::Verified { identity, .. } => identity.peers.clone(),
        _ => None,
    };
    // A first-contact device is stored as a placeholder AP, so its
    // saved role alone cannot gate AP peer reconciliation. The freshly
    // discovered identity role must also count.
    let verified_is_ap = matches!(&result, PollResult::Verified { identity, .. }
        if identity.role == crate::read_contract::Role::Ap);
    let status_started = Instant::now();
    let status_result = inventory
        .record_poll_status(queue, &lease, &device.fence(), at, &result, clock)
        .await;
    record_first_contact_timing(first_contact, id, read_elapsed, status_started, &result);
    match status_result {
        Ok(commit) => {
            if commit.applied && commit.verified {
                ap_locator::reconcile_verified_peers(
                    inventory,
                    &device,
                    id,
                    revision,
                    peers.as_deref(),
                    verified_is_ap,
                    deadline,
                )
                .await?;
            }
            if commit.applied {
                tracing::info!(device_id = id, verified = commit.verified, "poll.completed");
            }
            Ok(if commit.verified {
                PollOutcome::Verified(peers)
            } else {
                PollOutcome::Unverified(observe_reason(&result, commit.verified))
            })
        }
        Err(ObservationError::UnconfirmedCommit {
            operation_key: key, ..
        }) => Ok(PollOutcome::Readback(PollReadback::Result { key, lease })),
        Err(error) => Err(error),
    }
}

fn record_first_contact_timing(
    first_contact: bool,
    id: i64,
    read_elapsed: Duration,
    status_started: Instant,
    result: &PollResult,
) {
    if first_contact && load_timing_enabled() {
        let outcome = match result {
            PollResult::Verified { .. } => "verified",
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
    let result = match read_full(inventory, device, deadline).await {
        Ok((
            ReadOutcome::Verified {
                identity,
                observed_at,
            },
            discovered,
        )) => {
            return (
                observed_at.as_second(),
                PollResult::Verified {
                    identity,
                    discovered,
                },
            );
        }
        Ok((ReadOutcome::TrustPending(pin), _)) => PollResult::TrustPending(pin),
        Err(ReadError::CertificateChanged) => {
            let pending = match read_target(device, deadline, None, None).await {
                Ok((ReadOutcome::TrustPending(pin), _)) => Some(pin),
                _ => None,
            };
            PollResult::CertificateChanged(pending)
        }
        Err(error @ (ReadError::Transport | ReadError::Deadline)) => {
            // Credential-free HTTP fallback with its own bounded probe
            // timeout: the HTTPS deadline is already expired here, so
            // gating the probe on it would never run for `Deadline`.
            let port = device
                .http_probe_port
                .unwrap_or(crate::bootstrap::inventory::probe::HTTP_PROBE_PORT);
            let classify = crate::bootstrap::inventory::probe::classify_https_failure;
            let classified = match device.ip.parse::<IpAddr>() {
                Ok(ip) => classify(ip, port, error).await,
                Err(_) => error,
            };
            PollResult::Failed(classified)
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
    read_full(inventory, device, deadline)
        .await
        .map(|(outcome, _)| outcome)
}

async fn read_full(
    inventory: &Inventory,
    device: &PollDevice,
    deadline: Instant,
) -> Result<(ReadOutcome, Option<DiscoveredIdentity>), ReadError> {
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
) -> Result<(ReadOutcome, Option<DiscoveredIdentity>), ReadError> {
    let ip = device.ip.parse().map_err(|_| ReadError::InvalidResponse)?;
    let credential = Credential {
        username: secret.map_or("", |secret| secret.username.as_str()),
        password: secret.map_or("", |secret| secret.password.as_str()),
    };
    let target = Target {
        address: SocketAddr::new(ip, device.target_port.unwrap_or(HTTPS_PORT)),
        approved_pin,
        expected: &device.expected(),
        deadline,
    };
    timeout_at_read(deadline, vendors::poll(&device.vendor, target, &credential)).await?
}

#[cfg(test)]
mod tests;
