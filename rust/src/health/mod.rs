use axum::{Json, extract::State, http::StatusCode};
use serde::Serialize;

use crate::bootstrap::storage::Database;

#[derive(Serialize)]
pub(crate) struct Health {
    status: &'static str,
    db: &'static str,
}

pub(crate) async fn check(State(database): State<Database>) -> (StatusCode, Json<Health>) {
    let (code, status, db) = if database.is_available().await {
        (StatusCode::OK, "ok", "ok")
    } else {
        (StatusCode::SERVICE_UNAVAILABLE, "degraded", "unavailable")
    };
    tracing::debug!(name: "health.checked", outcome = status, db, "health.checked");
    (code, Json(Health { status, db }))
}
