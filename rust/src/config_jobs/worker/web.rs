use std::sync::Arc;

use axum::{
    Extension, Json, Router,
    extract::{Path, State},
    http::StatusCode,
    response::IntoResponse,
    routing::post,
};
use sqlx::SqlitePool;

use super::{Error, Queue, Worker};

#[derive(Clone)]
struct RunState {
    worker: Worker,
    pool: SqlitePool,
    queue: Arc<Queue<crate::admission::ClaimWriter>>,
}

pub(crate) fn admin_router(
    worker: Worker,
    pool: SqlitePool,
    queue: Arc<Queue<crate::admission::ClaimWriter>>,
) -> Router {
    Router::new()
        .route("/api/config-jobs/{id}/run", post(run_approved))
        .with_state(RunState {
            worker,
            pool,
            queue,
        })
}

async fn run_approved(
    State(state): State<RunState>,
    Extension(_admin): Extension<crate::auth::Admin>,
    Path(job_id): Path<i64>,
) -> impl IntoResponse {
    match state
        .worker
        .run_approved_job(&state.pool, &state.queue, job_id)
        .await
    {
        Ok(()) => (
            StatusCode::OK,
            Json(serde_json::json!({"job_id": job_id, "state": "done"})),
        ),
        Err(Error::Unarmed) => (
            StatusCode::CONFLICT,
            Json(
                serde_json::json!({"detail": "Arm this configuration job with a hardware key before running it."}),
            ),
        ),
        Err(Error::NotEligible) => (
            StatusCode::CONFLICT,
            Json(
                serde_json::json!({"detail": "This configuration job is not eligible to run now."}),
            ),
        ),
        Err(error) => {
            tracing::error!(%error, job_id, "config_worker.manual_run_failed");
            (
                StatusCode::SERVICE_UNAVAILABLE,
                Json(serde_json::json!({"detail": "The configuration job could not run."})),
            )
        }
    }
}
