use axum::{Extension, Json, extract::State, http::StatusCode};
use serde::Serialize;
use serde_json::{Value, json};

use super::{Admin, Store, rollout};

#[derive(sqlx::FromRow, Serialize)]
struct Radio {
    site: Option<String>,
    ip: Option<String>,
    model: String,
    starting_version: String,
    target_version: String,
    phase: String,
    elapsed_seconds: Option<i64>,
}

#[derive(sqlx::FromRow, Serialize)]
struct ResultRow {
    rollout_id: i64,
    ip: Option<String>,
    device_id: i64,
    status: String,
}

pub(super) async fn read(
    State(store): State<Store>,
    admin: Extension<Admin>,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    let Json(mut data) = rollout::list_rollouts(State(store.clone()), admin.clone()).await?;
    let db = store.database.clone();
    data["window"] = rollout::next_window(State(store), admin)
        .await
        .map_or(Value::Null, |Json(window)| window);
    let id = data["work"]["id"].as_i64();
    let unavailable = |error: sqlx::Error| {
        tracing::error!(?error, "firmware.live_failed");
        (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({"detail":"Cannot read firmware activity."})),
        )
    };
    let mut tx = db.begin().await.map_err(unavailable)?;
    data["stopped"] = json!(crate::stop::stopped(&mut tx).await.map_err(unavailable)?);
    if let Some(id) = id {
        let (completed, active, queued, held): (i64, i64, i64, i64) = sqlx::query_as(
            "SELECT count(*) FILTER (WHERE d.status='succeeded'),
                    count(*) FILTER (WHERE d.status='in_flight'),
                    count(*) FILTER (WHERE d.status='pending' AND NOT
                        (r.status='held' AND d.device_id IS r.held_device_id)),
                    count(*) FILTER (WHERE d.status IN ('failed','held') OR
                        (d.status='pending' AND r.status='held' AND d.device_id=r.held_device_id))
             FROM firmware_rollout_devices d JOIN firmware_rollouts r ON r.id=d.rollout_id
             WHERE r.id=?",
        )
        .bind(id)
        .fetch_one(&mut *tx)
        .await
        .map_err(unavailable)?;
        data["counts"] = json!({"completed":completed,"active":active,"queued":queued,"held":held});
        let radios = sqlx::query_as::<_, Radio>(
            "SELECT s.name AS site,i.ip,d.model,d.starting_version,d.target_version,
                    coalesce(a.state,'preflight') AS phase,
                    max(0,unixepoch()-unixepoch(a.created_at)) AS elapsed_seconds
             FROM firmware_rollout_devices d
             LEFT JOIN sites s ON s.id=d.site_id
             LEFT JOIN devices i ON i.id=d.device_id
             LEFT JOIN firmware_attempts a ON a.id=d.attempt_id AND a.device_id=d.device_id
             WHERE d.rollout_id=? AND d.status='in_flight' ORDER BY d.position",
        )
        .bind(id)
        .fetch_all(&mut *tx)
        .await
        .map_err(unavailable)?;
        data["radios"] = json!(radios);
        data["halt_evidence"] = json!(
            rollout::present::halt_evidence(&mut tx, id, true)
                .await
                .map_err(unavailable)?
        );
        let seconds: Option<f64> = sqlx::query_scalar(
            "SELECT avg(seconds) FROM (
                SELECT unixepoch(updated_at)-unixepoch(created_at) AS seconds
                FROM firmware_attempts WHERE state='succeeded' AND unixepoch(updated_at)>unixepoch(created_at)
                ORDER BY id DESC LIMIT 50)",
        ).fetch_one(&mut *tx).await.map_err(unavailable)?;
        data["seconds_per_update"] = json!(seconds);
    }
    let recent = sqlx::query_as::<_, ResultRow>(
        "SELECT d.rollout_id,i.ip,d.device_id,
                CASE WHEN d.status='succeeded' THEN 'Completed' ELSE 'Held' END AS status
         FROM (SELECT id,status,held_device_id,updated_at FROM firmware_rollouts
               ORDER BY id DESC LIMIT 25) r
         JOIN firmware_rollout_devices d ON d.rollout_id=r.id
         LEFT JOIN devices i ON i.id=d.device_id
         LEFT JOIN firmware_attempts a ON a.id=d.attempt_id
         WHERE d.status='succeeded' OR (r.status='held' AND
            (d.status IN ('held','failed') OR d.device_id=r.held_device_id))
         ORDER BY coalesce(a.updated_at,r.updated_at) DESC,r.id DESC,d.position DESC LIMIT 5",
    )
    .fetch_all(&mut *tx)
    .await
    .map_err(unavailable)?;
    data["recent"] = json!(recent);
    tx.commit().await.map_err(unavailable)?;
    Ok(Json(data))
}
