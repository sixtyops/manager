use axum::{
    Json,
    extract::State,
    http::{StatusCode, header},
    response::IntoResponse,
};
use serde::Serialize;

use crate::bootstrap::storage::Database;

#[derive(Serialize)]
pub(crate) struct Health {
    status: &'static str,
    db: &'static str,
}

pub(crate) async fn check(State(database): State<Database>) -> impl IntoResponse {
    let (code, status, db) = if database.is_available().await {
        (StatusCode::OK, "ok", "ok")
    } else {
        (StatusCode::SERVICE_UNAVAILABLE, "degraded", "unavailable")
    };
    tracing::debug!(name: "health.checked", outcome = status, db, "health.checked");
    (
        code,
        [
            (header::CACHE_CONTROL, "no-store"),
            (header::X_CONTENT_TYPE_OPTIONS, "nosniff"),
            (header::X_FRAME_OPTIONS, "DENY"),
            (header::REFERRER_POLICY, "same-origin"),
        ],
        Json(Health { status, db }),
    )
}
