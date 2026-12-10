use std::net::IpAddr;

use axum::{
    Extension, Json, Router,
    extract::{Path, State},
    http::{HeaderMap, StatusCode, header},
    response::{IntoResponse, Response},
    routing::{get, post},
};
use serde::Deserialize;
use serde_json::json;

use crate::{
    auth::{Admin, AuthError, InventoryActor, Submission},
    bootstrap::{
        inventory::{Inventory, InventoryError},
        write_gate::SharedWritePermit,
    },
    queue::backup::{BackupOutcome, BackupStatus, valid_key},
};

pub(crate) use super::backup::Backups;
use super::backup::Error;

pub(crate) fn router(backups: Backups) -> Router {
    Router::new()
        .route("/api/configs/{ip}/poll", post(start))
        .route("/api/configs/{ip}/poll/{operation}", get(status))
        .with_state(backups)
}

async fn start(
    State(backups): State<Backups>,
    Extension(actor): Extension<InventoryActor>,
    Extension(gate): Extension<SharedWritePermit>,
    Path(ip): Path<IpAddr>,
    headers: HeaderMap,
) -> Result<Response, Error> {
    let mut keys = headers.get_all("idempotency-key").iter();
    let operation = keys
        .next()
        .and_then(|key| key.to_str().ok())
        .ok_or(AuthError::Input)?;
    if keys.next().is_some() {
        return Err(AuthError::Input.into());
    }
    let ip = ip.to_canonical();
    let (id, key) = operation_key(&backups, &actor, ip, operation).await?;
    match backups
        .start(ip, id, actor.identity().1.to_owned(), key, gate)
        .await?
    {
        Some(result) => finished(&result),
        None => Ok(accepted(ip, operation)),
    }
}

async fn status(
    State(backups): State<Backups>,
    Extension(actor): Extension<InventoryActor>,
    Path((ip, operation)): Path<(IpAddr, String)>,
) -> Result<Response, Error> {
    let ip = ip.to_canonical();
    let (_, key) = operation_key(&backups, &actor, ip, &operation).await?;
    Ok(match backups.status(&key).await? {
        BackupStatus::Pending => accepted(ip, &operation),
        BackupStatus::Missing => reply(StatusCode::NOT_FOUND, "Config backup operation not found."),
        BackupStatus::Retryable => reply(
            StatusCode::CONFLICT,
            "Retry the backup with the same idempotency key.",
        ),
        BackupStatus::Finished(result) => return finished(&result),
    })
}

fn finished(result: &str) -> Result<Response, Error> {
    let body = match serde_json::from_str(result)? {
        BackupOutcome::Saved(decision) => json!({
            "success": true, "changed": decision.changed, "config_hash": decision.config_hash, "id": decision.id,
        }),
        BackupOutcome::Failed { code } => json!({"success": false, "code": code}),
    };
    Ok(Json(body).into_response())
}

async fn operation_key(
    backups: &Backups,
    actor: &InventoryActor,
    ip: IpAddr,
    operation: &str,
) -> Result<(i64, String), Error> {
    if !actor.can_write() {
        return Err(AuthError::Forbidden.into());
    }
    let id = backups.device_id(ip).await?;
    let actor_id = actor.identity().0;
    let key = format!("backup:{id}:{actor_id}:{operation}");
    if actor_id <= 0 || !valid_key(id, &key) {
        return Err(AuthError::Input.into());
    }
    Ok((id, key))
}

fn accepted(ip: IpAddr, operation: &str) -> Response {
    let url = format!("/api/configs/{ip}/poll/{operation}");
    (
        StatusCode::ACCEPTED,
        [(header::LOCATION, url.clone())],
        Json(json!({"status_url": url})),
    )
        .into_response()
}

fn reply(status: StatusCode, detail: &str) -> Response {
    (status, Json(json!({"detail": detail}))).into_response()
}

impl IntoResponse for Error {
    fn into_response(self) -> Response {
        let status = match self {
            Self::Auth(error) => return error.into_response(),
            Self::DeviceMissing => StatusCode::NOT_FOUND,
            Self::Unverified => StatusCode::CONFLICT,
            _ => StatusCode::SERVICE_UNAVAILABLE,
        };
        reply(status, &self.to_string())
    }
}

pub(crate) fn pin_router(inventory: Inventory) -> Router {
    Router::new()
        .route("/api/devices/{id}/pin-approval", post(approve_pin))
        .with_state(inventory)
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Approval {
    fingerprint: String,
}

async fn approve_pin(
    State(inventory): State<Inventory>,
    Extension(admin): Extension<Admin>,
    Path(id): Path<i64>,
    Submission { input, .. }: Submission<Approval>,
) -> Result<StatusCode, InventoryError> {
    let hex = input.fingerprint.as_bytes();
    if hex.len() != 64 || !hex.iter().all(u8::is_ascii_hexdigit) {
        return Err(InventoryError::Input);
    }
    let mut pin = [0; 32];
    for (pair, byte) in hex.as_chunks::<2>().0.iter().zip(&mut pin) {
        let digits = std::str::from_utf8(pair).map_err(|_| InventoryError::Input)?;
        *byte = u8::from_str_radix(digits, 16).map_err(|_| InventoryError::Input)?;
    }
    inventory.approve_poll_pin(&admin, id, &pin).await?;
    Ok(StatusCode::NO_CONTENT)
}
