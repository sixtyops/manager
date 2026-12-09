use std::{
    collections::BTreeSet,
    future::{Future, ready},
    ops::Bound::Excluded,
    sync::Arc,
    time::Duration,
};

use axum::{
    Extension,
    extract::{
        State,
        ws::{Message, WebSocket, WebSocketUpgrade},
    },
    http::StatusCode,
    response::Response,
};
use jiff::Timestamp;
use serde_json::{Value, json};
use tokio::time::{Instant, sleep_until, timeout_at};

use crate::auth::SocketSession;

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
        .on_upgrade(move |mut socket| async move {
            let _permit = permit;
            tokio::select! {
                biased;
                () = inventory.store.database.close_event() => {}
                () = session.invalidated() => {}
                result = stream(&inventory, &session, &mut socket) => {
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
    socket: &mut WebSocket,
) -> Result<(), InventoryError> {
    let mut revision = inventory.revision.subscribe();
    let mut delivery = Delivery::default();
    loop {
        drop(revision.borrow_and_update());
        let sampled_at = Instant::now();
        let now = Timestamp::now();
        let read = read_until(socket, async {
            if session.validate().await.is_err() {
                return Ok(None);
            }
            inventory.topology_at(now).await.map(Some)
        });
        let current = if let Some(deadline) = delivery.deadline {
            timeout_at(deadline, read).await.ok().flatten()
        } else {
            read.await
        };
        let Some(current) = current.transpose()?.flatten() else {
            return Ok(());
        };
        let expires = current.expires_at.map(|expiry| {
            let millis = expiry.saturating_mul(1000) - now.as_millisecond();
            sampled_at + Duration::from_millis(u64::try_from(millis).unwrap_or_default())
        });
        let caught_up = delivery
            .update(current, socket, || revision.has_changed().unwrap_or(false))
            .await;
        match caught_up {
            None => return Ok(()),
            Some(false) => continue,
            Some(true) => delivery.caught_up(),
        }
        let reconcile = Instant::now() + MAX_LAG;
        let wake = expires.map_or(reconcile, |expiry| expiry.min(reconcile));
        if read_until(socket, async {
            tokio::select! {
                _ = revision.changed() => {}
                () = sleep_until(wake) => {}
            }
        })
        .await
        .is_none()
        {
            return Ok(());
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

async fn read_until<T>(socket: &mut WebSocket, work: impl Future<Output = T>) -> Option<T> {
    tokio::pin!(work);
    loop {
        tokio::select! {
            result = &mut work => return Some(result),
            message = socket.recv() => match message {
                None | Some(Err(_) | Ok(Message::Close(_))) => return None,
                Some(Ok(_)) => {}
            }
        }
    }
}

trait FrameWriter {
    fn write_frame(&mut self, event: Value, deadline: Instant)
    -> impl Future<Output = bool> + Send;
}

impl FrameWriter for WebSocket {
    async fn write_frame(&mut self, event: Value, deadline: Instant) -> bool {
        tokio::select! {
            biased;
            message = self.recv() => {
                if matches!(message, None | Some(Err(_) | Ok(Message::Close(_)))) {
                    return false;
                }
            }
            () = ready(()) => {}
        }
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
                    || old.role != new.role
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
