use std::{collections::BTreeSet, sync::Arc, time::Duration};

use axum::{
    extract::{
        State,
        ws::{Message, WebSocket, WebSocketUpgrade},
    },
    response::Response,
};
use serde_json::{Value, json};
use tokio::time::{Instant, sleep_until, timeout_at};

use super::{Device, Inventory, InventoryError, topology::Topology};

const MAX_LAG: Duration = Duration::from_secs(30);
pub(super) const MAX_SUBSCRIBERS: u16 = 32;

pub(super) async fn upgrade(
    State(inventory): State<Inventory>,
    upgrade: WebSocketUpgrade,
) -> Result<Response, InventoryError> {
    let permit = Arc::clone(&inventory.subscribers)
        .try_acquire_owned()
        .map_err(|_| InventoryError::Subscribers)?;
    Ok(upgrade
        .max_message_size(1024)
        .max_frame_size(1024)
        .on_upgrade(move |mut socket| async move {
            let _permit = permit;
            tokio::select! {
                () = inventory.store.database.close_event() => {}
                result = stream(&inventory, &mut socket) => {
                    if result.is_err() {
                        tracing::warn!("inventory.websocket.read_failed");
                    }
                }
            }
        }))
}

async fn stream(inventory: &Inventory, socket: &mut WebSocket) -> Result<(), InventoryError> {
    let mut revision = inventory.revision.subscribe();
    let mut sent = inventory.topology().await?;
    if !send(socket, snapshot(&sent), Instant::now() + MAX_LAG).await {
        return Ok(());
    }

    let mut deadline = None;
    loop {
        drop(revision.borrow_and_update());
        let mut current = inventory.topology().await?;
        if current.sites != sent.sites {
            let limit = *deadline.get_or_insert_with(|| Instant::now() + MAX_LAG);
            if !send(socket, snapshot(&current), limit).await {
                break;
            }
            std::mem::swap(&mut sent.sites, &mut current.sites);
        }
        let ids: BTreeSet<_> = sent
            .devices
            .keys()
            .chain(current.devices.keys())
            .copied()
            .collect();
        for id in ids {
            if revision.has_changed().unwrap_or_default()
                || current.expires.is_some_and(|at| Instant::now() >= at)
            {
                break;
            }
            let old = sent.devices.get(&id);
            let new = current.devices.remove(&id);
            let events = device_events(id, old, new.as_ref(), &current.at);
            for event in events.into_iter().flatten() {
                let limit = *deadline.get_or_insert_with(|| Instant::now() + MAX_LAG);
                if !send(socket, event, limit).await {
                    return Ok(());
                }
            }
            if let Some(device) = new {
                sent.devices.insert(id, device);
            } else {
                sent.devices.remove(&id);
            }
        }

        if revision.has_changed().unwrap_or_default()
            || current.expires.is_some_and(|at| Instant::now() >= at)
        {
            continue;
        }
        deadline = None;
        let reread = Instant::now() + MAX_LAG;
        tokio::select! {
            _ = revision.changed() => {}
            () = sleep_until(current.expires.map_or(reread, |at| at.min(reread))) => {}
            message = socket.recv() => {
                if matches!(message, None | Some(Err(_) | Ok(Message::Close(_)))) {
                    break;
                }
            }
        }
    }
    Ok(())
}

fn snapshot(topology: &Topology) -> Value {
    json!({"type": "topology_update", "topology": topology.snapshot()})
}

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

async fn send(socket: &mut WebSocket, value: Value, until: Instant) -> bool {
    if Instant::now() > until {
        return false;
    }
    timeout_at(until, socket.send(Message::Text(value.to_string().into())))
        .await
        .is_ok_and(|result| result.is_ok())
}
