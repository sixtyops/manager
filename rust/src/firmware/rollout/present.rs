//! Presentation and grant-status helpers for rollout HTTP handlers.

use axum::{Json, http::StatusCode};
use serde_json::{Value, json};
use sqlx::SqlitePool;

use crate::auth::Admin;

use super::{Rollout, RolloutError, Status, members};

pub(super) fn api_error(status: StatusCode, detail: &str) -> (StatusCode, Json<Value>) {
    (status, Json(json!({"detail": detail})))
}

pub(super) fn rollout_error(error: &RolloutError) -> (StatusCode, Json<Value>) {
    if let RolloutError::Database(sqlx::Error::Database(db_err)) = error
        && db_err.is_unique_violation()
    {
        return api_error(
            StatusCode::CONFLICT,
            "A rollout already exists for this maintenance window.",
        );
    }
    let detail = error.to_string();
    let status = match error {
        RolloutError::Empty | RolloutError::Invalid => StatusCode::BAD_REQUEST,
        RolloutError::Transition
        | RolloutError::Stale
        | RolloutError::NotYetOpen
        | RolloutError::Attempt(_) => StatusCode::CONFLICT,
        RolloutError::Database(sqlx::Error::RowNotFound) => StatusCode::NOT_FOUND,
        RolloutError::Database(_) => StatusCode::INTERNAL_SERVER_ERROR,
    };
    api_error(status, &detail)
}

pub(super) async fn grant_is_active(
    db: &SqlitePool,
    rollout: &Rollout,
) -> Result<bool, (StatusCode, Json<Value>)> {
    let first = rollout.status == Status::Queued;
    sqlx::query_scalar::<_, bool>(
        "SELECT EXISTS(SELECT 1 FROM armed_grants g \
         JOIN hardware_keys k ON k.id=g.key_id AND k.revoked_at IS NULL \
         JOIN users u ON u.id=g.user_id AND u.enabled=1 AND u.role='admin' \
         LEFT JOIN armed_grant_dispatch_bindings b ON b.grant_id=g.id \
         WHERE g.plan_digest=? AND g.window_key=? AND g.revoked_at IS NULL \
           AND g.expires_at>unixepoch() AND ((g.consumed_at IS NULL AND b.grant_id IS NULL) OR (b.job_kind=? AND b.job_id=?)) \
           AND (?=0 OR g.consumed_at IS NULL))",
    )
    .bind(&rollout.plan_digest)
    .bind(&rollout.window_key)
    .bind(crate::arming::DispatchJobKind::FirmwareRollout.as_str()).bind(rollout.id)
    .bind(first)
    .fetch_one(db)
    .await
    .map_err(|_| {
        api_error(
            StatusCode::INTERNAL_SERVER_ERROR,
            "Hardware arming state is unavailable.",
        )
    })
}

pub(super) async fn view(
    db: &SqlitePool,
    rollout: &Rollout,
) -> Result<Value, (StatusCode, Json<Value>)> {
    view_with_evidence(db, rollout, false).await
}

pub(super) async fn view_with_evidence(
    db: &SqlitePool,
    rollout: &Rollout,
    evidence: bool,
) -> Result<Value, (StatusCode, Json<Value>)> {
    Ok(json!({
        "id": rollout.id,
        "job_id": rollout.job_id,
        "status": rollout.status.as_str(),
        "window_key": rollout.window_key,
        "plan_digest": rollout.plan_digest,
        "scheduled": rollout.scheduled,
        "start_utc_ms": rollout.start_utc_ms,
        "cutoff_utc_ms": rollout.cutoff_utc_ms,
        "held_device_id": rollout.held_device_id,
        "held_reason": rollout.held_reason,
        "members": members(db, rollout.id, evidence).await.map_err(|error| rollout_error(&error))?,
    }))
}

pub(super) async fn audit(
    db: &SqlitePool,
    admin: &Admin,
    event: &str,
    id: i64,
) -> Result<(), (StatusCode, Json<Value>)> {
    let mut tx = db.begin_with("BEGIN IMMEDIATE").await.map_err(|_| {
        api_error(
            StatusCode::INTERNAL_SERVER_ERROR,
            "Firmware rollout audit failed.",
        )
    })?;
    admin.record(&mut tx, event, id).await.map_err(|_| {
        api_error(
            StatusCode::INTERNAL_SERVER_ERROR,
            "Firmware rollout audit failed.",
        )
    })?;
    tx.commit().await.map_err(|_| {
        api_error(
            StatusCode::INTERNAL_SERVER_ERROR,
            "Firmware rollout audit failed.",
        )
    })?;
    Ok(())
}
