use axum::{
    Extension, Json, Router,
    extract::{Path, State},
    http::StatusCode,
    response::{IntoResponse, Response},
    routing::post,
};
use serde_json::{Value, json};
use sqlx::{SqliteConnection, SqlitePool};

use crate::{
    admission::audit::{self, Outcome},
    auth::{self, AuthError, InventoryActor},
};

pub(crate) async fn status(pool: &SqlitePool, id: i64) -> sqlx::Result<Option<Json<Value>>> {
    let row: Option<JobStatus> = sqlx::query_as(
        "SELECT j.state, a.cancelled_at IS NOT NULL AS cancelled, a.dispatch_audit_id,
                EXISTS(SELECT 1 FROM config_job_stages s WHERE s.job_id = j.id AND s.state = 'held') AS stage_held,
                w.id AS attempt_id, w.outcome,
                w.pre_push_id, w.pre_push_at, w.post_push_id, w.post_push_at
         FROM config_job_admission a JOIN queue_jobs j ON j.id = a.job_id
         LEFT JOIN config_write_attempts w ON w.id = (
             SELECT max(id) FROM config_write_attempts WHERE job_id = a.job_id
         ) WHERE j.id = ?",
    )
    .bind(id)
    .fetch_optional(pool)
    .await?;
    Ok(row.map(|job| job.response(id)))
}

#[derive(sqlx::FromRow)]
struct JobStatus {
    state: String,
    cancelled: bool,
    dispatch_audit_id: Option<i64>,
    stage_held: bool,
    attempt_id: Option<i64>,
    outcome: Option<String>,
    pre_push_id: Option<i64>,
    pre_push_at: Option<i64>,
    post_push_id: Option<i64>,
    post_push_at: Option<i64>,
}

impl JobStatus {
    fn response(self, job_id: i64) -> Json<Value> {
        let state = if self.cancelled && self.dispatch_audit_id.is_none() {
            "cancelled"
        } else {
            &self.state
        };
        let mut job = json!({"job_id": job_id, "state": state});
        if let Some(id) = self.dispatch_audit_id {
            job["attempt"] = json!({"id": id, "state": "recovery_pending"});
            if self.stage_held {
                job["hold_reason"] =
                    json!("Write outcome unconfirmed. Verify device state before retrying.");
            }
        } else if let (Some(id), Some(outcome)) = (self.attempt_id, self.outcome) {
            job["attempt"] = json!({"id": id, "state": outcome});
        }
        if let Some(id) = self.pre_push_id {
            job["attempt"]["pre_push"] = json!({"id": id, "captured_at": self.pre_push_at});
        }
        if let Some(id) = self.post_push_id {
            job["attempt"]["post_push"] = json!({"id": id, "captured_at": self.post_push_at});
        }
        if self.cancelled && self.dispatch_audit_id.is_some() {
            job["cancel_requested"] = json!(true);
        }
        Json(job)
    }
}

#[derive(Debug, thiserror::Error)]
enum CancelError {
    #[error(transparent)]
    Auth(#[from] AuthError),
    #[error("The configuration job does not exist.")]
    Missing,
    #[error("Only the submitter or an administrator can cancel this job.")]
    Forbidden,
    #[error("This configuration job has finished.")]
    Finished,
}

impl From<sqlx::Error> for CancelError {
    fn from(error: sqlx::Error) -> Self {
        Self::Auth(error.into())
    }
}

impl IntoResponse for CancelError {
    fn into_response(self) -> Response {
        let status = match self {
            Self::Auth(error) => return error.into_response(),
            Self::Missing => StatusCode::NOT_FOUND,
            Self::Forbidden => StatusCode::FORBIDDEN,
            Self::Finished => StatusCode::CONFLICT,
        };
        (status, Json(json!({"detail": self.to_string()}))).into_response()
    }
}

async fn cancel(
    State(pool): State<SqlitePool>,
    Extension(actor): Extension<InventoryActor>,
    Path(id): Path<i64>,
) -> Result<StatusCode, CancelError> {
    let mut tx = pool.begin_with("BEGIN IMMEDIATE").await?;
    let (actor_id, submitter, state, cancelled, active): (i64, String, String, bool, bool) =
        sqlx::query_as(
            "SELECT a.actor_id, a.actor, j.state, a.cancelled_at IS NOT NULL,
                    a.dispatch_audit_id IS NOT NULL
             FROM config_job_admission a JOIN queue_jobs j ON j.id = a.job_id WHERE j.id = ?",
        )
        .bind(id)
        .fetch_optional(&mut *tx)
        .await?
        .ok_or(CancelError::Missing)?;
    let (caller_id, username) = actor.identity();
    if !actor.is_admin() && (caller_id != actor_id || username != submitter) {
        return Err(CancelError::Forbidden);
    }
    if !cancelled {
        if matches!(state.as_str(), "done" | "failed") {
            return Err(CancelError::Finished);
        }
        sqlx::query(
            "UPDATE config_job_admission SET cancelled_at = CAST(unixepoch('subsec') * 1000 AS INTEGER)
             WHERE job_id = ?",
        )
        .bind(id)
        .execute(&mut *tx)
        .await?;
        if !active {
            sqlx::query(
                "UPDATE queue_jobs SET state = 'held', updated_at = CAST(unixepoch('subsec') * 1000 AS INTEGER)
                 WHERE id = ?",
            )
            .bind(id)
            .execute(&mut *tx)
            .await?;
            sqlx::query(
                "UPDATE queue_site_leases SET job_id = NULL, owner = NULL, expires_at = NULL
                 WHERE job_id = ?",
            )
            .bind(id)
            .execute(&mut *tx)
            .await?;
        }
        audit::record(
            &mut tx,
            username,
            &auth::request_id()?,
            "config_job.cancel",
            Some(id),
            Outcome::Accepted,
        )
        .await?;
    }
    tx.commit().await?;
    Ok(StatusCode::NO_CONTENT)
}

pub(crate) fn router(pool: SqlitePool) -> Router {
    Router::new()
        .route("/api/config-jobs/{id}/cancel", post(cancel))
        .with_state(pool)
}

pub(crate) async fn prepare_restore(conn: &mut SqliteConnection) -> sqlx::Result<bool> {
    let active: bool = sqlx::query_scalar(
        "SELECT EXISTS (SELECT 1 FROM main.config_job_admission WHERE dispatch_audit_id IS NOT NULL)
             OR EXISTS (SELECT 1 FROM main.config_write_attempts WHERE outcome IS NULL)",
    )
    .fetch_one(&mut *conn)
    .await?;
    if active {
        return Ok(false);
    }
    sqlx::raw_sql(
        "DELETE FROM main.config_write_attempts;
         UPDATE main.config_job_admission SET cancelled_at = NULL;",
    )
    .execute(conn)
    .await?;
    Ok(true)
}

pub(crate) async fn backup_has_active(conn: &mut SqliteConnection) -> sqlx::Result<bool> {
    let has_admission: bool = sqlx::query_scalar(
        "SELECT EXISTS (SELECT 1 FROM backup.sqlite_schema WHERE name = 'config_job_admission')",
    )
    .fetch_one(&mut *conn)
    .await?;
    if has_admission
        && sqlx::query_scalar(
            "SELECT EXISTS (
                 SELECT 1 FROM backup.config_job_admission WHERE dispatch_audit_id IS NOT NULL
             )",
        )
        .fetch_one(&mut *conn)
        .await?
    {
        return Ok(true);
    }
    let has_attempts: bool = sqlx::query_scalar(
        "SELECT EXISTS (SELECT 1 FROM backup.sqlite_schema WHERE name = 'config_write_attempts')",
    )
    .fetch_one(&mut *conn)
    .await?;
    if !has_attempts {
        return Ok(false);
    }
    sqlx::query_scalar(
        "SELECT EXISTS (SELECT 1 FROM backup.config_write_attempts WHERE outcome IS NULL)",
    )
    .fetch_one(conn)
    .await
}
