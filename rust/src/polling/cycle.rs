use super::reconcile_next;
use super::{
    ActivePoll, Arc, DEFAULT_POLL_SLOTS, DRAIN_BUDGET, FIRST_CONTACT_SITE_LEASE_BLOCKS,
    FIRST_CONTACT_SLOTS, Inventory, PendingPoll, PollFn, PollOutcome, PollStaleness, Queue,
    STALE_CHECK_INTERVAL, STALE_COUNT_BUDGET, clock, load_timing_enabled, poll_kind,
};
use crate::admission::ClaimWriter;
use std::{
    collections::{HashMap, VecDeque},
    sync::atomic::Ordering,
    time::Duration,
};
use tokio::{
    sync::{RwLock, watch},
    task::{Id, JoinSet},
    time::{Instant, MissedTickBehavior, interval, interval_at, timeout_at},
};

pub(super) async fn run_with_poll(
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
                        (error.id(), PollOutcome::Unverified("task_failed"))
                    });
                    outcome.inspect_payload();
                    if let Some(device) = active.remove(&task) {
                        tracing::trace!(device_id = device.id, site_id = device.site, poll_kind = ?device.kind, "poll.slot_cleared");
                        let retry_after_contention = matches!(&outcome, PollOutcome::SiteBusy);
                        match outcome {
                            PollOutcome::Verified(_) => staleness.succeeded(Instant::now()),
                            PollOutcome::Readback(readback) => pending.push_back(PendingPoll { device, readback }),
                            PollOutcome::SiteBusy | PollOutcome::Unverified(_) => {}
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
                _ = stale_tick.tick() => report_staleness(&inventory, &mut staleness).await,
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
                                PollOutcome::Unverified("storage_failed")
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
pub(super) enum PollKind {
    FirstContact,
    Health,
}

pub(super) fn reserve_polls(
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

pub(super) async fn drain<T: Send + 'static>(mut tasks: JoinSet<T>, deadline: Instant) {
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

async fn report_staleness(inventory: &Inventory, staleness: &mut PollStaleness) {
    if let Ok(Ok(target_count)) =
        tokio::time::timeout(STALE_COUNT_BUDGET, inventory.pollable_target_count()).await
    {
        staleness.report(Instant::now(), target_count);
    }
}
