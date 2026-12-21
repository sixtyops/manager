use std::{collections::BTreeSet, future::Future, ops::Bound::Excluded, sync::Arc, time::Duration};

use axum::{
    Extension,
    extract::{
        State,
        ws::{Message, WebSocket, WebSocketUpgrade},
    },
    http::StatusCode,
    response::Response,
};
use futures_util::{
    SinkExt, StreamExt,
    stream::{SplitSink, SplitStream},
};
use jiff::Timestamp;
use serde_json::{Value, json};
use tokio::time::{Instant, sleep_until, timeout_at};

use crate::{admission::active_job, auth::SocketSession};

use super::{Device, Inventory, InventoryError, topology::Topology};

const MAX_LAG: Duration = Duration::from_secs(30);

pub(super) async fn upgrade(
    State(inventory): State<Inventory>,
    Extension(session): Extension<SocketSession>,
    upgrade: WebSocketUpgrade,
) -> Result<Response, StatusCode> {
    let permit = Arc::clone(&inventory.subscribers)
        .try_acquire_owned()
        .map_err(|_| StatusCode::SERVICE_UNAVAILABLE)?;
    Ok(upgrade
        .max_message_size(1024)
        .max_frame_size(1024)
        .on_upgrade(move |socket| async move {
            let _permit = permit;
            let (writer, reader) = socket.split();
            tokio::select! {
                biased;
                () = inventory.store.database.close_event() => {}
                () = session.invalidated() => {}
                () = disconnected(reader) => {}
                result = stream(&inventory, &session, writer) => {
                    if result.is_err() {
                        tracing::warn!("inventory.websocket.read_failed");
                    }
                }
            }
        }))
}

async fn stream(
    inventory: &Inventory,
    session: &SocketSession,
    mut writer: SplitSink<WebSocket, Message>,
) -> Result<(), InventoryError> {
    let mut revision = inventory.revision.subscribe();
    let mut jobs = inventory.job_revision.subscribe();
    let mut last_job = None;
    let mut delivery = Delivery::default();
    loop {
        drop(revision.borrow_and_update());
        drop(jobs.borrow_and_update());
        let sampled_at = Instant::now();
        let now = Timestamp::now();
        let read = async {
            if session.validate().await.is_err() {
                return Ok(None);
            }
            let topology = inventory.topology_at(now).await?;
            let job = active_job(&inventory.store.database, last_job).await?;
            Ok::<_, InventoryError>(Some((topology, job)))
        };
        let current = if let Some(deadline) = delivery.deadline {
            timeout_at(deadline, read).await.ok()
        } else {
            Some(read.await)
        };
        let Some((current, job)) = current.transpose()?.flatten() else {
            return Ok(());
        };
        let expires = current.expires_at.map(|expiry| {
            let millis = expiry.saturating_mul(1000) - now.as_millisecond();
            sampled_at + Duration::from_millis(u64::try_from(millis).unwrap_or_default())
        });
        let caught_up = delivery
            .update(current, &mut writer, || {
                revision.has_changed().unwrap_or(false)
            })
            .await;
        let Some(caught_up) = caught_up else {
            return Ok(());
        };
        if let Some((id, frame)) = job {
            let deadline = lag_deadline(&mut delivery.deadline, Instant::now());
            if !writer.write_frame(frame, deadline).await {
                return Ok(());
            }
            last_job = Some(id);
        }
        if !caught_up || jobs.has_changed().unwrap_or(false) {
            continue;
        }
        delivery.caught_up();
        let reconcile = Instant::now() + MAX_LAG;
        let wake = expires.map_or(reconcile, |expiry| expiry.min(reconcile));
        tokio::select! {
            _ = revision.changed() => {}
            _ = jobs.changed() => {}
            () = sleep_until(wake) => {}
        }
    }
}

#[derive(Default)]
struct Delivery {
    sent: Option<Topology>,
    deadline: Option<Instant>,
    last_device: Option<i64>,
}

impl Delivery {
    fn caught_up(&mut self) {
        self.deadline = None;
    }

    async fn update(
        &mut self,
        mut current: Topology,
        writer: &mut impl FrameWriter,
        changed: impl Fn() -> bool,
    ) -> Option<bool> {
        if self
            .sent
            .as_ref()
            .is_none_or(|sent| current.sites != sent.sites)
        {
            let deadline = lag_deadline(&mut self.deadline, Instant::now());
            if !writer.write_frame(snapshot(&current), deadline).await {
                return None;
            }
            self.sent = Some(current);
            return Some(!changed());
        }

        let sent = self.sent.as_mut()?;
        let ids: BTreeSet<_> = sent
            .devices
            .keys()
            .chain(current.devices.keys())
            .copied()
            .collect();
        let split = self.last_device.unwrap_or(i64::MIN);
        for id in ids
            .range((Excluded(split), std::ops::Bound::Unbounded))
            .chain(ids.range(..=split))
        {
            let old = sent.devices.get(id);
            let new = current.devices.remove(id);
            let events = device_events(*id, old, new.as_ref(), &current.at);
            if events.iter().all(Option::is_none) {
                continue;
            }
            let deadline = lag_deadline(&mut self.deadline, Instant::now());
            for event in events.into_iter().flatten() {
                if !writer.write_frame(event, deadline).await {
                    return None;
                }
            }
            if let Some(device) = new {
                sent.devices.insert(*id, device);
            } else {
                sent.devices.remove(id);
            }
            self.last_device = Some(*id);
            if changed() {
                return Some(false);
            }
        }
        Some(true)
    }
}

fn lag_deadline(deadline: &mut Option<Instant>, now: Instant) -> Instant {
    *deadline.get_or_insert(now + MAX_LAG + Duration::from_nanos(1))
}

fn snapshot(topology: &Topology) -> Value {
    json!({"type": "topology_update", "topology": topology.snapshot()})
}

async fn disconnected(mut reader: SplitStream<WebSocket>) {
    while let Some(Ok(message)) = reader.next().await {
        if matches!(message, Message::Close(_)) {
            return;
        }
    }
}

trait FrameWriter {
    fn write_frame(&mut self, event: Value, deadline: Instant)
    -> impl Future<Output = bool> + Send;
}

impl FrameWriter for SplitSink<WebSocket, Message> {
    async fn write_frame(&mut self, event: Value, deadline: Instant) -> bool {
        send_before(deadline, self.send(Message::Text(event.to_string().into()))).await
    }
}

async fn send_before<E>(deadline: Instant, write: impl Future<Output = Result<(), E>>) -> bool {
    Instant::now() < deadline
        && timeout_at(deadline, write)
            .await
            .is_ok_and(|result| result.is_ok())
}

#[cfg(test)]
mod tests;
fn device_events(
    id: i64,
    old: Option<&Device>,
    new: Option<&Device>,
    at: &str,
) -> [Option<Value>; 2] {
    let link = |device: &Device| (device.site_id, device.parent_device_id);
    let status = |device: &Device| (device.status, device.last_seen_at);
    [
        (old.map(link) != new.map(link)
            || old.zip(new).is_some_and(|(old, new)| {
                old.ip != new.ip
                    || old.vendor != new.vendor
                    || old.model != new.model
                    || old.peer_hint != new.peer_hint
                    || old.role != new.role
                    || old.snooze_until != new.snooze_until
                    || old.snooze_reason != new.snooze_reason
            }))
        .then(|| {
            json!({
                "type": "topology.changed", "device_id": id,
                "parent_id": new.and_then(|device| device.parent_device_id),
                "site_id": new.map(|device| device.site_id), "at": at
            })
        }),
        new.filter(|new| old.map(status) != Some(status(new)))
            .map(|new| {
                json!({
                    "type": "status.changed", "device_id": id, "status": new.status,
                    "last_seen_at": new.last_seen_at, "at": at
                })
            }),
    ]
}
