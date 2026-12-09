use std::net::IpAddr;

use axum::{
    Extension, Form, Json, Router,
    extract::{Path, State},
    http::StatusCode,
    response::{IntoResponse, Response},
    routing::{get, post},
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::auth::{AuthError, InventoryActor, Submission};

use super::{
    Row,
    poll::{Error, Outcome},
};

pub(crate) use super::poll::Backups;

pub(crate) fn router(backups: Backups) -> Router {
    Router::new()
        .route("/api/configs/{ip}", get(history))
        .route("/api/configs/{ip}/latest", get(latest))
        .route("/api/configs/{ip}/snapshot/{id}", get(snapshot))
        .route("/api/configs/{ip}/poll", post(poll))
        .route("/api/configs/{ip}/poll/{operation}", get(status))
        .with_state(backups)
}

#[derive(Deserialize)]
struct Page {
    limit: Option<u32>,
    offset: Option<u32>,
}

#[derive(Serialize, sqlx::FromRow)]
struct Metadata {
    id: i64,
    captured_at: i64,
    config_hash: String,
}

async fn history(
    State(backups): State<Backups>,
    Path(ip): Path<IpAddr>,
    Form(page): Form<Page>,
) -> Result<Json<Value>, Error> {
    let history: Vec<Metadata> = sqlx::query_as(
        "SELECT s.id, s.captured_at, s.config_hash FROM config_snapshots AS s
         JOIN devices AS d ON d.id = s.device_id WHERE d.ip = ?
         ORDER BY s.id DESC LIMIT ? OFFSET ?",
    )
    .bind(ip.to_canonical().to_string())
    .bind(page.limit.unwrap_or(20).clamp(1, 500))
    .bind(page.offset.unwrap_or(0))
    .fetch_all(&backups.store.database)
    .await?;
    Ok(Json(json!({ "history": history })))
}

async fn latest(State(backups): State<Backups>, Path(ip): Path<IpAddr>) -> Result<Response, Error> {
    detail(backups, ip, None).await
}

async fn snapshot(
    State(backups): State<Backups>,
    Path((ip, id)): Path<(IpAddr, i64)>,
) -> Result<Response, Error> {
    detail(backups, ip, Some(id)).await
}

async fn detail(backups: Backups, ip: IpAddr, id: Option<i64>) -> Result<Response, Error> {
    let ip = ip.to_canonical().to_string();
    let slot = backups.store.slot_readers.read().await;
    let mut tx = backups.store.database.begin().await?;
    let row: Option<Row> = sqlx::query_as(
        "SELECT s.* FROM config_snapshots AS s JOIN devices AS d ON d.id = s.device_id
         WHERE d.ip = ? AND (? IS NULL OR s.id = ?) ORDER BY s.id DESC LIMIT 1",
    )
    .bind(&ip)
    .bind(id)
    .bind(id)
    .fetch_optional(&mut *tx)
    .await?;
    let Some(row) = row else {
        return Ok(reply(StatusCode::NOT_FOUND, "Config snapshot not found"));
    };
    let (generation, keys) = backups
        .store
        .verified_keyring(&mut tx)
        .await
        .map_err(super::SnapshotError::from)?;
    drop(slot);
    let config = row
        .decrypt(generation, &keys)
        .map_err(super::SnapshotError::from)?
        .config;
    Ok(Json(json!({
        "id": row.id, "ip": ip, "captured_at": row.captured_at,
        "config_hash": row.config_hash, "config_json": config,
    }))
    .into_response())
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Poll {
    operation_id: String,
}

async fn poll(
    State(backups): State<Backups>,
    Extension(actor): Extension<InventoryActor>,
    Path(ip): Path<IpAddr>,
    Submission { input, .. }: Submission<Poll>,
) -> Result<Response, Error> {
    operation_request(backups, actor, ip, &input.operation_id, true).await
}

async fn status(
    State(backups): State<Backups>,
    Extension(actor): Extension<InventoryActor>,
    Path((ip, operation)): Path<(IpAddr, String)>,
) -> Result<Response, Error> {
    operation_request(backups, actor, ip, &operation, false).await
}

async fn operation_request(
    backups: Backups,
    actor: InventoryActor,
    ip: IpAddr,
    operation: &str,
    start: bool,
) -> Result<Response, Error> {
    if !actor.can_write() {
        return Err(AuthError::Forbidden.into());
    }
    if operation.is_empty()
        || operation.len() > 64
        || !operation
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || b"_-".contains(&byte))
    {
        return Ok(reply(StatusCode::BAD_REQUEST, "Use a valid operation ID."));
    }
    let ip = ip.to_canonical();
    let key = backups.key(&ip.to_string(), &actor, operation).await?;
    let outcome = if start {
        backups.run(ip, &actor, operation, &key).await?
    } else {
        let Some(outcome) = backups.status(&key).await? else {
            return Ok(reply(
                StatusCode::NOT_FOUND,
                "Config backup operation not found",
            ));
        };
        outcome
    };
    Ok(match outcome {
        Some(Outcome::Saved(decision)) => Json(json!({
            "success": true, "changed": decision.changed, "config_hash": decision.config_hash,
            "id": decision.id,
        }))
        .into_response(),
        Some(Outcome::Failed { code }) => (
            if start {
                StatusCode::BAD_GATEWAY
            } else {
                StatusCode::OK
            },
            Json(json!({"success": false, "code": code})),
        )
            .into_response(),
        None => {
            let url = format!("/api/configs/{ip}/poll/{operation}");
            (
                StatusCode::ACCEPTED,
                [(axum::http::header::LOCATION, url.clone())],
                Json(json!({"status_url": url})),
            )
                .into_response()
        }
    })
}

fn reply(status: StatusCode, detail: &str) -> Response {
    (status, Json(json!({"detail": detail}))).into_response()
}

impl IntoResponse for Error {
    fn into_response(self) -> Response {
        let status = match self {
            Self::Auth(error) => return error.into_response(),
            Self::Missing => StatusCode::NOT_FOUND,
            Self::Unverified => StatusCode::CONFLICT,
            Self::Busy
            | Self::Queue(_)
            | Self::Database(_)
            | Self::Snapshot(_)
            | Self::Result
            | Self::Encode(_) => StatusCode::SERVICE_UNAVAILABLE,
        };
        reply(status, &self.to_string())
    }
}
