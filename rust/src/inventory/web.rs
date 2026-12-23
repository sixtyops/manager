use axum::{
    Extension, Form, Json, Router,
    extract::{Path, State},
    http::StatusCode,
    response::{IntoResponse, Response},
    routing::{get, post},
};
use serde::Deserialize;
use serde_json::{Value, json};

use crate::{
    auth::{InventoryActor, Submission},
    recovery::StoreError,
};

use super::{Change, DeviceInput, Inventory, InventoryError, SiteFields};

pub(crate) fn router(inventory: Inventory) -> Router {
    Router::new()
        .merge(super::snooze::routes())
        .route("/api/topology", get(topology))
        .route("/ws", get(super::realtime::upgrade))
        .route("/api/sites", get(sites).post(create_site))
        .route(
            "/api/sites/{id}",
            axum::routing::put(edit_site).delete(delete_site),
        )
        .route("/api/devices", post(create_device))
        .route("/api/devices/probe-tls", post(super::probe::probe_tls))
        .route(
            "/api/devices/{id}",
            axum::routing::put(edit_device).delete(delete_device),
        )
        .route("/api/devices/{id}/retry-poll", post(retry_poll))
        .route(
            "/api/devices/{id}/sync-site-from-snmp",
            post(sync_site_from_snmp),
        )
        .route(
            "/api/devices/{id}/snmp-location/stage",
            post(stage_snmp_location),
        )
        .route(
            "/api/aps",
            get(devices).post(create_ap).layer(Extension(("ap", "aps"))),
        )
        .route("/api/cpes", get(devices).layer(Extension(("cpe", "cpes"))))
        .route("/api/switches", get(switches))
        .with_state(inventory)
}

#[derive(Deserialize)]
struct Page {
    limit: Option<i64>,
    offset: Option<i64>,
    site_id: Option<i64>,
}

impl Page {
    fn bounds(&self) -> Result<(i64, i64), InventoryError> {
        let limit = self.limit.unwrap_or(100);
        let offset = self.offset.unwrap_or(0);
        if !(1..=500).contains(&limit) || offset < 0 {
            return Err(InventoryError::Input);
        }
        Ok((limit, offset))
    }
}

async fn sites(
    State(inventory): State<Inventory>,
    Form(page): Form<Page>,
) -> Result<Json<Value>, InventoryError> {
    let (limit, offset) = page.bounds()?;
    Ok(Json(
        json!({ "sites": inventory.sites(limit, offset).await? }),
    ))
}

async fn devices(
    State(inventory): State<Inventory>,
    Extension((role, key)): Extension<(&'static str, &'static str)>,
    Form(page): Form<Page>,
) -> Result<Json<Value>, InventoryError> {
    let (limit, offset) = page.bounds()?;
    let devices = inventory.devices(role, page.site_id, limit, offset).await?;
    Ok(Json(json!({ (key): devices })))
}

async fn switches(Form(page): Form<Page>) -> Result<Json<Value>, InventoryError> {
    page.bounds()?;
    Ok(Json(json!({ "switches": [] })))
}

async fn create_site(
    State(inventory): State<Inventory>,
    Extension(actor): Extension<InventoryActor>,
    body: Submission<SiteFields>,
) -> Result<Json<Value>, InventoryError> {
    let name = body.input.name.as_deref().map(str::trim).map(str::to_owned);
    let id = inventory
        .change(&actor, Change::SaveSite(None, body.input))
        .await?;
    Ok(Json(json!({ "id": id, "name": name })))
}

async fn create_device(
    State(inventory): State<Inventory>,
    Extension(actor): Extension<InventoryActor>,
    body: Submission<DeviceInput>,
) -> Result<Json<Value>, InventoryError> {
    let ip = body.input.ip.to_canonical();
    let id = inventory
        .change(&actor, Change::SaveDevice(None, body.input))
        .await?;
    Ok(Json(json!({ "id": id, "ip": ip })))
}

async fn create_ap(
    State(inventory): State<Inventory>,
    Extension(actor): Extension<InventoryActor>,
    body: Submission<DeviceInput>,
) -> Result<Json<Value>, InventoryError> {
    if !actor.is_admin() {
        return Err(InventoryError::Forbidden);
    }
    if body.input.role.is_some_and(|role| role != super::Role::Ap)
        || body.input.inline_transport()? != super::Transport::Tls
    {
        return Err(InventoryError::Input);
    }
    let ip = body.input.ip.to_canonical();
    let id = inventory
        .change(&actor, Change::SaveDevice(None, body.input))
        .await?;
    Ok(Json(json!({ "id": id, "ip": ip })))
}

async fn edit_site(
    State(inventory): State<Inventory>,
    Extension(actor): Extension<InventoryActor>,
    Path(id): Path<i64>,
    body: Submission<SiteFields>,
) -> Result<Json<Value>, InventoryError> {
    inventory
        .change(&actor, Change::SaveSite(Some(id), body.input))
        .await?;
    Ok(Json(json!({ "success": true })))
}

async fn edit_device(
    State(inventory): State<Inventory>,
    Extension(actor): Extension<InventoryActor>,
    Path(id): Path<i64>,
    body: Submission<DeviceInput>,
) -> Result<Json<Value>, InventoryError> {
    inventory
        .change(&actor, Change::SaveDevice(Some(id), body.input))
        .await?;
    Ok(Json(json!({ "success": true })))
}

async fn retry_poll(
    State(inventory): State<Inventory>,
    Extension(actor): Extension<InventoryActor>,
    Path(id): Path<i64>,
) -> Result<Json<Value>, InventoryError> {
    inventory.change(&actor, Change::RetryPoll(id)).await?;
    Ok(Json(json!({ "status": "scheduled", "device_id": id })))
}

async fn delete_site(
    State(inventory): State<Inventory>,
    Extension(actor): Extension<InventoryActor>,
    Path(id): Path<i64>,
) -> Result<Json<Value>, InventoryError> {
    inventory.change(&actor, Change::DeleteSite(id)).await?;
    Ok(Json(json!({ "success": true })))
}

async fn sync_site_from_snmp(
    State(inventory): State<Inventory>,
    Extension(actor): Extension<InventoryActor>,
    Path(id): Path<i64>,
) -> Result<Json<Value>, InventoryError> {
    Ok(Json(
        super::snmp_sync::sync_site_from_snmp(&inventory, &actor, id).await?,
    ))
}

async fn stage_snmp_location(
    State(inventory): State<Inventory>,
    Extension(actor): Extension<InventoryActor>,
    Path(id): Path<i64>,
) -> Result<(StatusCode, Json<Value>), InventoryError> {
    Ok((
        StatusCode::CREATED,
        Json(super::snmp_sync::stage_snmp_location(&inventory, &actor, id).await?),
    ))
}

async fn delete_device(
    State(inventory): State<Inventory>,
    Extension(actor): Extension<InventoryActor>,
    Path(id): Path<i64>,
) -> Result<Json<Value>, InventoryError> {
    inventory.change(&actor, Change::DeleteDevice(id)).await?;
    Ok(Json(json!({ "success": true })))
}

impl IntoResponse for InventoryError {
    fn into_response(self) -> Response {
        if let InventoryError::Database(ref error) = self {
            tracing::warn!(
                route = "inventory",
                kind = inventory_error_kind(error),
                "inventory storage unavailable"
            );
        }
        let status = match self {
            Self::Input => StatusCode::BAD_REQUEST,
            Self::Forbidden | Self::AdminRequired => StatusCode::FORBIDDEN,
            Self::Missing => StatusCode::NOT_FOUND,
            Self::RetryCooldown => StatusCode::TOO_MANY_REQUESTS,
            Self::PendingFingerprint
            | Self::NoPollError
            | Self::Conflict
            | Self::Secret(StoreError::Unverified) => StatusCode::CONFLICT,
            Self::Database(_) | Self::Secret(_) | Self::Audit(_) => {
                tracing::error!("inventory.unavailable");
                StatusCode::SERVICE_UNAVAILABLE
            }
        };
        (status, Json(json!({ "detail": self.to_string() }))).into_response()
    }
}

fn inventory_error_kind(error: &sqlx::Error) -> &'static str {
    match error {
        sqlx::Error::PoolTimedOut => "pool_timeout",
        sqlx::Error::Database(error) => sqlite_error_kind(error.code().as_deref(), error.message()),
        _ => "other",
    }
}

fn sqlite_error_kind(code: Option<&str>, message: &str) -> &'static str {
    let message = message.to_ascii_lowercase();
    if code.is_some_and(|code| code == "5" || code == "6")
        || message.contains("database is locked")
        || message.contains("database is busy")
    {
        "sqlite_busy"
    } else {
        "other"
    }
}

async fn topology(State(inventory): State<Inventory>) -> Result<Json<Value>, InventoryError> {
    Ok(Json(inventory.topology().await?.snapshot()))
}

#[cfg(test)]
mod error_kind_tests {
    use super::inventory_error_kind;
    use super::sqlite_error_kind;

    #[test]
    fn classifies_pool_timeout() {
        assert_eq!(
            inventory_error_kind(&sqlx::Error::PoolTimedOut),
            "pool_timeout"
        );
    }

    #[test]
    fn classifies_other_errors() {
        assert_eq!(inventory_error_kind(&sqlx::Error::RowNotFound), "other");
    }

    #[test]
    fn classifies_sqlite_busy() {
        assert_eq!(sqlite_error_kind(Some("5"), "other"), "sqlite_busy");
    }
}
