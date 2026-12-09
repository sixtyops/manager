use axum::{
    Extension, Json, Router,
    extract::State,
    routing::{get, post},
};
use serde::{Deserialize, Serialize};
use sqlx::{SqliteConnection, SqlitePool};

use crate::{
    admission::audit::{self, Outcome},
    auth::{Admin, AuthError},
};

#[derive(Serialize, sqlx::FromRow)]
pub(crate) struct Stop {
    stopped: bool,
    actor: Option<String>,
    reason: Option<String>,
    stopped_at: Option<i64>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Change {
    #[serde(default = "stop_by_default")]
    stopped: bool,
    reason: Option<String>,
}

const fn stop_by_default() -> bool {
    true
}

const READ_STOP: &str = "SELECT stopped_at IS NOT NULL AS stopped, actor, reason, stopped_at
                         FROM config_stop WHERE singleton = 1";

pub(crate) async fn stopped(conn: &mut SqliteConnection) -> sqlx::Result<bool> {
    sqlx::query_scalar("SELECT stopped_at IS NOT NULL FROM config_stop WHERE singleton = 1")
        .fetch_one(conn)
        .await
}

async fn read(State(pool): State<SqlitePool>) -> Result<Json<Stop>, AuthError> {
    Ok(Json(sqlx::query_as(READ_STOP).fetch_one(&pool).await?))
}

async fn change(
    State(pool): State<SqlitePool>,
    Extension(admin): Extension<Admin>,
    Json(input): Json<Change>,
) -> Result<Json<Stop>, AuthError> {
    Ok(Json(
        update(&pool, &admin, input.stopped, input.reason.as_deref()).await?,
    ))
}

pub(crate) async fn update(
    pool: &SqlitePool,
    admin: &Admin,
    should_stop: bool,
    reason: Option<&str>,
) -> Result<Stop, AuthError> {
    let mut tx = pool.begin_with("BEGIN IMMEDIATE").await?;
    let current: Stop = sqlx::query_as(READ_STOP).fetch_one(&mut *tx).await?;
    if current.stopped == should_stop {
        tx.rollback().await?;
        return Ok(current);
    }
    let outcome = if should_stop {
        let reason = reason
            .map(str::trim)
            .filter(|reason| !reason.is_empty() && reason.len() <= 1024)
            .ok_or(AuthError::Input)?;
        sqlx::query("UPDATE config_stop SET actor = ?, reason = ?, stopped_at = unixepoch() WHERE singleton = 1")
            .bind(admin.username()).bind(reason).execute(&mut *tx).await?;
        audit::refuse_pending(&mut tx).await?;
        sqlx::query(
            "UPDATE queue_site_leases SET job_id = NULL, owner = NULL, expires_at = NULL
             WHERE job_id IN (SELECT j.id FROM queue_jobs j
                JOIN config_job_admission a ON a.job_id = j.id WHERE j.state = 'claimed')",
        )
        .execute(&mut *tx)
        .await?;
        sqlx::query(
            "UPDATE queue_jobs SET state = 'held', updated_at = CAST(unixepoch('subsec') * 1000 AS INTEGER)
             WHERE state IN ('queued', 'claimed') AND id IN (SELECT job_id FROM config_job_admission)",
        ).execute(&mut *tx).await?;
        Outcome::Accepted
    } else {
        sqlx::query("UPDATE config_stop SET actor = NULL, reason = NULL, stopped_at = NULL WHERE singleton = 1")
            .execute(&mut *tx).await?;
        Outcome::Cleared
    };
    audit::record(
        &mut tx,
        admin.username(),
        admin.request_id(),
        "stop",
        None,
        outcome,
    )
    .await?;
    let state = sqlx::query_as(READ_STOP).fetch_one(&mut *tx).await?;
    tx.commit().await?;
    Ok(state)
}

pub(crate) fn read_router(pool: SqlitePool) -> Router {
    Router::new()
        .route("/api/config/stop", get(read))
        .with_state(pool)
}

pub(crate) fn write_router(pool: SqlitePool) -> Router {
    Router::new()
        .route("/api/config/stop", post(change))
        .with_state(pool)
}
