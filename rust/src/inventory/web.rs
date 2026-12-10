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
        .route("/api/topology", get(topology))
        .route("/ws", get(super::realtime::upgrade))
        .route("/api/sites", get(sites).post(create_site))
        .route(
            "/api/sites/{id}",
            axum::routing::put(edit_site).delete(delete_site),
        )
        .route("/api/devices", post(create_device))
        .route(
            "/api/devices/{id}",
            axum::routing::put(edit_device).delete(delete_device),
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
    if body.input.role != super::Role::Ap {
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

async fn delete_site(
    State(inventory): State<Inventory>,
    Extension(actor): Extension<InventoryActor>,
    Path(id): Path<i64>,
) -> Result<Json<Value>, InventoryError> {
    inventory.change(&actor, Change::DeleteSite(id)).await?;
    Ok(Json(json!({ "success": true })))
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
        let status = match self {
            Self::Input => StatusCode::BAD_REQUEST,
            Self::Forbidden => StatusCode::FORBIDDEN,
            Self::Missing => StatusCode::NOT_FOUND,
            Self::Conflict | Self::Secret(StoreError::Unverified) => StatusCode::CONFLICT,
            Self::Database(_) | Self::Secret(_) | Self::Audit(_) => {
                tracing::error!("inventory.unavailable");
                StatusCode::SERVICE_UNAVAILABLE
            }
        };
        (status, Json(json!({ "detail": self.to_string() }))).into_response()
    }
}

async fn topology(State(inventory): State<Inventory>) -> Result<Json<Value>, InventoryError> {
    Ok(Json(inventory.topology().await?.snapshot()))
}
