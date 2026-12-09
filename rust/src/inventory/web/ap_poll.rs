use std::{net::IpAddr, time::Duration};

use axum::{
    Extension, Json,
    extract::{Path, State},
    http::StatusCode,
};
use serde::Deserialize;
use serde_json::{Value, json};
use tokio::time::{sleep, timeout};
use zeroize::Zeroizing;

use crate::{
    auth::{InventoryActor, Submission},
    read_contract::Fingerprint,
};

use super::super::Role;
use super::{Change, DeviceInput, Inventory, InventoryError};

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Registration {
    ip: IpAddr,
    site_id: i64,
    model: String,
    username: Zeroizing<String>,
    password: Zeroizing<String>,
    fingerprint: Option<String>,
}

pub(super) async fn register(
    State(inventory): State<Inventory>,
    Extension(actor): Extension<InventoryActor>,
    body: Submission<Registration>,
) -> Result<(StatusCode, Json<Value>), InventoryError> {
    let fields = body.input;
    let model = fields.model.trim().as_bytes();
    if !model
        .get(..4)
        .is_some_and(|prefix| prefix.eq_ignore_ascii_case(b"TNA-"))
        || !model.get(4).is_some_and(u8::is_ascii_digit)
    {
        return Err(InventoryError::Input);
    }
    let pin = fields.fingerprint.as_deref().map(parse_pin).transpose()?;
    let ip = fields.ip.to_canonical();
    let device = DeviceInput {
        ip,
        site_id: fields.site_id,
        model: fields.model,
        vendor: "tachyon".into(),
        role: Role::Ap,
        parent_device_id: None,
        username: Some(fields.username),
        password: Some(fields.password),
    };
    let id = inventory
        .change(&actor, Change::RegisterAp(device, pin))
        .await?;
    let status = match timeout(Duration::from_secs(4), async {
        while !inventory.poll_has_observation(id).await? {
            sleep(Duration::from_millis(100)).await;
        }
        Ok::<_, InventoryError>(())
    })
    .await
    {
        Ok(Ok(())) => StatusCode::OK,
        _ => StatusCode::ACCEPTED,
    };
    Ok((status, Json(json!({ "id": id, "ip": ip }))))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct TrustApproval {
    fingerprint: String,
}

pub(super) async fn approve(
    State(inventory): State<Inventory>,
    Extension(actor): Extension<InventoryActor>,
    Path(id): Path<i64>,
    body: Submission<TrustApproval>,
) -> Result<StatusCode, InventoryError> {
    inventory
        .approve_poll_pin(&actor, id, &parse_pin(&body.input.fingerprint)?)
        .await?;
    Ok(StatusCode::NO_CONTENT)
}

fn parse_pin(input: &str) -> Result<Fingerprint, InventoryError> {
    if input.len() != 64 || !input.bytes().all(|byte| byte.is_ascii_hexdigit()) {
        return Err(InventoryError::Input);
    }
    let mut pin = [0; 32];
    for (offset, byte) in pin.iter_mut().enumerate() {
        *byte = u8::from_str_radix(&input[offset * 2..offset * 2 + 2], 16)
            .map_err(|_| InventoryError::Input)?;
    }
    Ok(pin)
}
