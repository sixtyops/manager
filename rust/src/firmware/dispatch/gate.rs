use axum::{Json, http::StatusCode};

use super::internal;

/// Lower write-gate snapshot revalidated immediately before each mutating
/// device write (`stage`, then `activate`). Read-only reconciliation after
/// `activate` has been sent is never gated.
#[derive(Clone)]
pub(super) struct WriteGate {
    pub(super) plan_digest: String,
    pub(super) window_key: String,
    pub(super) rollout_id: Option<i64>,
    pub(super) grant_id: i64,
    pub(super) weather: crate::weather::Guard,
    pub(super) weather_hold: std::sync::OnceLock<&'static str>,
    pub(super) start_utc_ms: Option<i64>,
    pub(super) cutoff_utc_ms: Option<i64>,
}

#[derive(Clone, Copy)]
pub(super) enum WritePhase {
    Start,
    Continue,
    Recovery,
}

/// Revalidate Global Stop, the scheduled window bounds, and the bound
/// admin grant immediately before a mutating write is sent. Callers must
/// not use this for read-only reconciliation after `activate` was sent.
pub(super) async fn write_gate_allows(
    database: &sqlx::SqlitePool,
    gate: &WriteGate,
    now_utc_ms: i64,
    phase: WritePhase,
) -> bool {
    let Ok(mut conn) = database.acquire().await else {
        return false;
    };
    write_gate_allows_on(&mut conn, gate, now_utc_ms, phase).await
}

pub(super) async fn write_gate_allows_on(
    conn: &mut sqlx::SqliteConnection,
    gate: &WriteGate,
    now_utc_ms: i64,
    phase: WritePhase,
) -> bool {
    let starting = matches!(phase, WritePhase::Start);
    let stopped = sqlx::query_scalar::<_, bool>(
        "SELECT stopped_at IS NOT NULL FROM config_stop WHERE singleton=1",
    )
    .fetch_one(&mut *conn)
    .await
    .unwrap_or(true);
    if stopped {
        return false;
    }
    if starting && gate.start_utc_ms.is_some_and(|start| now_utc_ms < start) {
        return false;
    }
    if starting
        && gate
            .cutoff_utc_ms
            .is_some_and(|cutoff| now_utc_ms >= cutoff)
    {
        return false;
    }
    if let Some(rollout_id) = gate.rollout_id {
        let rollout_row: Option<(String, String, String, i64, Option<i64>, i64)> = sqlx::query_as(
            "SELECT status, plan_digest, window_key, scheduled, start_utc_ms, cutoff_utc_ms \
             FROM firmware_rollouts WHERE id=?",
        )
        .bind(rollout_id)
        .fetch_optional(&mut *conn)
        .await
        .unwrap_or(None);
        let Some((
            status,
            db_plan_digest,
            db_window_key,
            scheduled,
            db_start_utc_ms,
            db_cutoff_utc_ms,
        )) = rollout_row
        else {
            return false;
        };
        if (status != "running" && (starting || status != "held"))
            || db_plan_digest != gate.plan_digest
            || db_window_key != gate.window_key
        {
            return false;
        }
        if starting
            && scheduled != 0
            && !db_start_utc_ms
                .is_some_and(|start| start <= now_utc_ms && now_utc_ms < db_cutoff_utc_ms)
        {
            return false;
        }
        if scheduled != 0 && !matches!(phase, WritePhase::Recovery) {
            let hold_reason = match gate.weather.cached(conn).await {
                Ok(status) => status.hold_reason(),
                Err(_) => Some(crate::weather::UNAVAILABLE),
            };
            if let Some(reason) = hold_reason {
                let _ = gate.weather_hold.set(reason);
                return false;
            }
        }
        if !starting {
            // Scheduled grants expire at cutoff. The bound grant authorizes this device's
            // active flash through recovery, subject to Stop and revocation.
            return sqlx::query_scalar(
                "SELECT EXISTS(SELECT 1 FROM armed_grants g
                 JOIN armed_grant_dispatch_bindings b ON b.grant_id=g.id
                 JOIN hardware_keys k ON k.id=g.key_id AND k.revoked_at IS NULL
                 JOIN users u ON u.id=g.user_id AND u.enabled=1 AND u.role='admin'
                 WHERE g.id=? AND g.revoked_at IS NULL AND g.plan_digest=? AND g.window_key=?
                   AND b.job_kind='firmware_rollout' AND b.job_id=?)",
            )
            .bind(gate.grant_id)
            .bind(&gate.plan_digest)
            .bind(&gate.window_key)
            .bind(rollout_id)
            .fetch_one(&mut *conn)
            .await
            .unwrap_or(false);
        }
        crate::arming::rollout_grant_is_active(
            conn,
            &gate.plan_digest,
            &gate.window_key,
            crate::arming::DispatchJobKind::FirmwareRollout,
            rollout_id,
        )
        .await
        .unwrap_or(false)
    } else {
        crate::arming::grant_is_active_by_id(conn, gate.grant_id)
            .await
            .unwrap_or(false)
    }
}

pub(super) async fn require_weather(
    guard: &crate::weather::Guard,
    conn: &mut sqlx::SqliteConnection,
) -> Result<(), (StatusCode, Json<serde_json::Value>)> {
    if let Some(reason) = guard.cached(conn).await.map_err(internal)?.hold_reason() {
        return Err((
            StatusCode::CONFLICT,
            Json(serde_json::json!({"detail": reason})),
        ));
    }
    Ok(())
}
