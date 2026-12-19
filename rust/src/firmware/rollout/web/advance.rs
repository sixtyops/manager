use axum::{Json, http::StatusCode};
use serde_json::Value;

use crate::{
    auth::Admin,
    firmware::{Store, concurrency::MAX_WAVE_CONCURRENCY},
};

use super::{api_error, step};

/// Shared single write path for HTTP step and the scheduled worker.
pub(crate) async fn advance_rollout(
    store: &Store,
    admin: &Admin,
    id: i64,
    max_concurrent: usize,
) -> Result<(), (StatusCode, Json<Value>)> {
    if !(1..=MAX_WAVE_CONCURRENCY).contains(&max_concurrent) {
        return Err(api_error(
            StatusCode::BAD_REQUEST,
            "Invalid max_concurrent.",
        ));
    }
    let (admission, mut response) = tokio::sync::mpsc::channel(1);
    let task_store = store.clone();
    let task_admin: Admin = admin.clone();
    if !store.cleanup.spawn_step(id, async move {
        let result = if max_concurrent > 1 {
            super::super::batch::execute_wave(
                &task_store,
                &task_admin,
                id,
                max_concurrent,
                &admission,
            )
            .await
        } else {
            step(&task_store, &task_admin, id, &admission).await
        };
        if let Err((status, body)) = &result
            && body.0["weather_hold"].as_bool() != Some(true)
        {
            tracing::warn!(rollout_id = id, %status, "firmware.step_failed");
        }
        let _ = admission.try_send(result.map(|()| StatusCode::OK));
    }) {
        return Err(api_error(
            StatusCode::CONFLICT,
            "A rollout step is already running or capacity is full.",
        ));
    }
    response.recv().await.ok_or_else(|| {
        api_error(
            StatusCode::INTERNAL_SERVER_ERROR,
            "Firmware step ended before admission.",
        )
    })??;
    Ok(())
}
