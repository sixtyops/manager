use axum::{
    Extension, Json, Router,
    extract::{Path, State},
    http::StatusCode,
    routing::{get, post},
};
use serde::Serialize;
use sqlx::SqlitePool;

use super::{audit, clock};
use crate::auth::{Admin, AuthError};

#[derive(Serialize, sqlx::FromRow)]
struct FailureHold {
    id: i64,
    window_start_date: String,
    window_cutoff_at: i64,
    job_id: i64,
    device_id: i64,
    failed_at: i64,
    failure_code: String,
}

async fn pending(State(pool): State<SqlitePool>) -> Result<Json<Option<FailureHold>>, AuthError> {
    let hold = sqlx::query_as(
        "SELECT id, window_start_date, window_cutoff_at, job_id, device_id, failed_at, failure_code
         FROM config_failure_holds WHERE resolved_at IS NULL ORDER BY id LIMIT 1",
    )
    .fetch_optional(&pool)
    .await?;
    Ok(Json(hold))
}

pub(super) async fn resolve(
    State(pool): State<SqlitePool>,
    Extension(admin): Extension<Admin>,
    Path(id): Path<i64>,
) -> Result<StatusCode, AuthError> {
    let mut tx = pool.begin_with("BEGIN IMMEDIATE").await?;
    let resolved_at: Option<Option<i64>> =
        sqlx::query_scalar("SELECT resolved_at FROM config_failure_holds WHERE id = ?")
            .bind(id)
            .fetch_optional(&mut *tx)
            .await?;
    match resolved_at {
        None => return Ok(StatusCode::NOT_FOUND),
        Some(Some(_)) => return Ok(StatusCode::NO_CONTENT),
        Some(None) => {}
    }
    sqlx::query("UPDATE config_failure_holds SET resolved_at = ? WHERE id = ?")
        .bind(clock().utc_ms)
        .bind(id)
        .execute(&mut *tx)
        .await?;
    audit::record(
        &mut tx,
        admin.username(),
        admin.request_id(),
        "failure_hold.resolved",
        Some(id),
        audit::Outcome::Cleared,
    )
    .await?;
    tx.commit().await?;
    Ok(StatusCode::NO_CONTENT)
}

pub(crate) fn admin_router(pool: SqlitePool) -> Router {
    Router::new()
        .route("/api/config/failure-hold", get(pending))
        .route("/api/config/failure-hold/{id}/resolve", post(resolve))
        .with_state(pool)
}
