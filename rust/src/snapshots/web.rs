use std::net::IpAddr;

use axum::{
    Extension, Form, Json, Router,
    extract::{Path, State},
    http::{HeaderValue, StatusCode, header},
    response::{IntoResponse, Response},
    routing::get,
};
use serde::Deserialize;
use serde_json::{Value, json};

use super::{SecretStore, SnapshotError, export::build_zip};

pub(crate) fn router(store: SecretStore) -> Router {
    Router::new()
        .route("/api/configs/export", get(export_fleet))
        .route("/api/configs/{ip}", get(history))
        .route("/api/configs/{ip}/latest", get(latest))
        .route("/api/configs/{ip}/download", get(download_device))
        .route("/api/configs/{ip}/snapshot/{id}", get(snapshot))
        .route("/api/configs/{ip}/diff", get(diff))
        .with_state(store)
}

#[derive(Deserialize)]
struct Page {
    limit: Option<u32>,
    offset: Option<u32>,
}

#[derive(Deserialize)]
struct Versions {
    a: i64,
    b: i64,
}

#[derive(Deserialize)]
struct DownloadQuery {
    snapshot_id: Option<i64>,
}

async fn download_device(
    State(store): State<SecretStore>,
    Extension(actor): Extension<crate::auth::InventoryActor>,
    Path(ip): Path<IpAddr>,
    Form(query): Form<DownloadQuery>,
) -> Result<Response, SnapshotError> {
    if !actor.can_write() {
        return Ok(StatusCode::FORBIDDEN.into_response());
    }
    let ip = ip.to_canonical().to_string();
    let Some(exported) = store.export_device_config(&ip, query.snapshot_id).await? else {
        return Ok(reply(StatusCode::NOT_FOUND, "Config snapshot not found"));
    };
    let filename = exported.single_filename();
    Ok(attachment(
        "application/json; charset=utf-8",
        &filename,
        exported.into_body(),
    ))
}

async fn export_fleet(
    State(store): State<SecretStore>,
    Extension(actor): Extension<crate::auth::InventoryActor>,
) -> Result<Response, SnapshotError> {
    if !actor.can_write() {
        return Ok(StatusCode::FORBIDDEN.into_response());
    }
    let entries = store.export_fleet_configs().await?;
    if entries.is_empty() {
        return Ok(reply(
            StatusCode::NOT_FOUND,
            "No config backups available to export.",
        ));
    }
    let archive = build_zip(&entries)?;
    Ok(attachment("application/zip", "fleet-configs.zip", archive))
}

fn attachment(content_type: &'static str, filename: &str, body: Vec<u8>) -> Response {
    let disposition = format!("attachment; filename=\"{filename}\"");
    let header_value = HeaderValue::from_str(&disposition)
        .unwrap_or_else(|_| HeaderValue::from_static("attachment"));
    (
        StatusCode::OK,
        [
            (header::CONTENT_TYPE, HeaderValue::from_static(content_type)),
            (header::CONTENT_DISPOSITION, header_value),
            (header::CACHE_CONTROL, HeaderValue::from_static("no-store")),
            (
                header::X_CONTENT_TYPE_OPTIONS,
                HeaderValue::from_static("nosniff"),
            ),
        ],
        body,
    )
        .into_response()
}

async fn diff(
    State(store): State<SecretStore>,
    Extension(actor): Extension<crate::auth::InventoryActor>,
    Path(ip): Path<IpAddr>,
    Form(versions): Form<Versions>,
) -> Result<Response, SnapshotError> {
    if !actor.can_write() {
        return Ok(StatusCode::FORBIDDEN.into_response());
    }
    let ip = ip.to_canonical().to_string();
    let Some(diff) = store.config_diff(&ip, versions.a, versions.b).await? else {
        return Ok(reply(StatusCode::NOT_FOUND, "Config snapshot not found"));
    };
    Ok(Json(diff).into_response())
}

async fn history(
    State(store): State<SecretStore>,
    Path(ip): Path<IpAddr>,
    Form(page): Form<Page>,
) -> Result<Json<Value>, SnapshotError> {
    let ip = ip.to_canonical().to_string();
    let limit = page.limit.unwrap_or(20).clamp(1, 500);
    let history = store
        .config_history(&ip, limit, page.offset.unwrap_or(0))
        .await?;
    Ok(Json(json!({ "history": history })))
}

async fn latest(
    State(store): State<SecretStore>,
    Extension(actor): Extension<crate::auth::InventoryActor>,
    Path(ip): Path<IpAddr>,
) -> Result<Response, SnapshotError> {
    detail(&store, &actor, ip, None).await
}

async fn snapshot(
    State(store): State<SecretStore>,
    Extension(actor): Extension<crate::auth::InventoryActor>,
    Path((ip, id)): Path<(IpAddr, i64)>,
) -> Result<Response, SnapshotError> {
    detail(&store, &actor, ip, Some(id)).await
}

/// Config content (detail, diff, download, export) is writer-only.
/// Viewers keep metadata-only `history`.
async fn detail(
    store: &SecretStore,
    actor: &crate::auth::InventoryActor,
    ip: IpAddr,
    id: Option<i64>,
) -> Result<Response, SnapshotError> {
    if !actor.can_write() {
        return Ok(StatusCode::FORBIDDEN.into_response());
    }
    let ip = ip.to_canonical().to_string();
    let Some(snapshot) = store.config_snapshot(&ip, id).await? else {
        return Ok(reply(StatusCode::NOT_FOUND, "Config snapshot not found"));
    };
    Ok(Json(snapshot).into_response())
}

fn reply(status: StatusCode, detail: &str) -> Response {
    (status, Json(json!({ "detail": detail }))).into_response()
}

impl IntoResponse for SnapshotError {
    fn into_response(self) -> Response {
        reply(
            StatusCode::SERVICE_UNAVAILABLE,
            "Config snapshot storage is unavailable.",
        )
    }
}
