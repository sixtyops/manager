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

#[derive(sqlx::FromRow, serde::Serialize)]
struct CurrentRadio {
    position: i64,
    id: i64,
    ip: Option<String>,
    model: String,
    #[serde(rename = "from")]
    starting_version: String,
    #[serde(rename = "to")]
    target_version: String,
    phase: String,
}

pub(super) async fn work(db: &SqlitePool, now: i64) -> Result<Value, (StatusCode, Json<Value>)> {
    let unavailable = || {
        api_error(
            StatusCode::INTERNAL_SERVER_ERROR,
            "Cannot read active firmware work.",
        )
    };
    // Find live work even if it is older than the recent history list.
    let rows = sqlx::query(
        "SELECT * FROM firmware_rollouts r WHERE status='running'
         OR (status='held' AND coalesce(held_reason,'')!='cutoff')
         OR (status='queued' AND scheduled=1 AND cutoff_utc_ms>? AND EXISTS (
             SELECT 1 FROM armed_grants g WHERE g.plan_digest=r.plan_digest AND g.window_key=r.window_key
             AND g.consumed_at IS NULL AND g.revoked_at IS NULL AND g.expires_at>unixepoch()))
         ORDER BY CASE status WHEN 'running' THEN 0 WHEN 'held' THEN 1 ELSE 2 END,
             CASE WHEN status='queued' THEN start_utc_ms END, id DESC",
    ).bind(now).fetch_all(db).await.map_err(|_| unavailable())?;
    for row in rows {
        let r = super::rollout_from(&row).map_err(|e| rollout_error(&e))?;
        if r.status == Status::Queued && !grant_is_active(db, &r).await? {
            continue;
        }
        let (total, verified): (i64, i64) =
            sqlx::query_as("SELECT count(*),count(*) FILTER (WHERE status='succeeded') FROM firmware_rollout_devices WHERE rollout_id=?")
                .bind(r.id)
                .fetch_one(db)
                .await
                .map_err(|_| unavailable())?;
        let current: Option<CurrentRadio> =
            sqlx::query_as(
                "SELECT d.position+1 AS position,d.device_id AS id,i.ip,d.model,d.starting_version,d.target_version,
             CASE WHEN d.status='in_flight' THEN coalesce(a.state,'starting') ELSE d.status END AS phase
             FROM firmware_rollout_devices d LEFT JOIN devices i ON i.id=d.device_id
             LEFT JOIN firmware_attempts a ON a.id=d.attempt_id AND a.device_id=d.device_id
             WHERE d.rollout_id=? AND (d.status!='succeeded' OR d.device_id=?)
             ORDER BY (d.device_id=?) DESC,(d.status='in_flight') DESC,d.position LIMIT 1",
            )
            .bind(r.id)
            .bind(r.held_device_id)
            .bind(r.held_device_id)
            .fetch_optional(db)
            .await
            .map_err(|_| unavailable())?;
        return Ok(
            json!({"id":r.id,"status":r.status.as_str(),"total":total,"verified":verified,"current":current,
            "reason":r.held_reason,"start_utc_ms":r.start_utc_ms,"window_key":r.window_key,
            "cutoff_utc_ms":r.cutoff_utc_ms}),
        );
    }
    Ok(Value::Null)
}

pub(super) async fn begin_admission(
    store: &crate::firmware::Store,
    scheduled: bool,
) -> Result<sqlx::Transaction<'static, sqlx::Sqlite>, (StatusCode, Json<Value>)> {
    let storage = |error: sqlx::Error| rollout_error(&error.into());
    if scheduled {
        store
            .weather
            .refresh(&store.database)
            .await
            .map_err(storage)?;
    }
    let mut tx = store
        .database
        .begin_with("BEGIN IMMEDIATE")
        .await
        .map_err(storage)?;
    if scheduled {
        let status = store.weather.cached(&mut tx).await.map_err(storage)?;
        if let Some(reason) = status.hold_reason() {
            return Err(api_error(StatusCode::CONFLICT, reason));
        }
    }
    Ok(tx)
}

pub(super) async fn check_dispatch_weather(
    store: &crate::firmware::Store,
) -> Result<(), (StatusCode, Json<Value>)> {
    let storage = |error: sqlx::Error| rollout_error(&error.into());
    store
        .weather
        .refresh(&store.database)
        .await
        .map_err(storage)?;
    let mut conn = store.database.acquire().await.map_err(storage)?;
    let status = store.weather.cached(&mut conn).await.map_err(storage)?;
    if let Some(reason) = status.hold_reason() {
        return Err((
            StatusCode::CONFLICT,
            Json(json!({"detail": reason, "weather_hold": true})),
        ));
    }
    Ok(())
}
