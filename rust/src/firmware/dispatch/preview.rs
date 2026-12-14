use axum::{
    Extension, Json,
    extract::State,
    http::{StatusCode, Uri},
};
use serde::Serialize;

use crate::auth::Admin;

use super::super::Store;

#[derive(Serialize)]
pub(in crate::firmware) struct AttemptPreview {
    plan_digest: String,
    window_key: String,
    model: String,
    running_version: String,
    target_version: String,
}

pub(in crate::firmware) async fn preview_attempt(
    State(store): State<Store>,
    Extension(_admin): Extension<Admin>,
    uri: Uri,
) -> Result<Json<AttemptPreview>, (StatusCode, Json<serde_json::Value>)> {
    let query: std::collections::HashMap<String, String> =
        url::form_urlencoded::parse(uri.query().unwrap_or_default().as_bytes())
            .into_owned()
            .collect();
    let device_id = query
        .get("device_id")
        .and_then(|value| value.parse::<i64>().ok())
        .unwrap_or_default();
    let sha256 = query.get("sha256").cloned().unwrap_or_default();
    if device_id <= 0
        || sha256.len() != 64
        || !sha256
            .bytes()
            .all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase())
    {
        return Err((
            StatusCode::BAD_REQUEST,
            Json(serde_json::json!({"detail":"Invalid device or SHA-256."})),
        ));
    }
    let device: Option<(String, String, Option<String>)> = sqlx::query_as(
        "SELECT model, role, firmware_version FROM devices WHERE id=? AND vendor='tachyon' COLLATE NOCASE",
    )
    .bind(device_id)
    .fetch_optional(&store.database)
    .await
    .map_err(super::internal)?;
    let Some((model, role, Some(running_version))) = device else {
        return Err((
            StatusCode::NOT_FOUND,
            Json(serde_json::json!({"detail":"CPE with a stored firmware version not found."})),
        ));
    };
    if !role.eq_ignore_ascii_case("cpe") {
        return Err((
            StatusCode::CONFLICT,
            Json(
                serde_json::json!({"detail":"Immediate firmware updates are available for CPEs only."}),
            ),
        ));
    }
    let target_version: Option<String> = sqlx::query_scalar(
        "SELECT p.target_version FROM firmware_approvals p JOIN firmware_artifacts a USING(sha256) \
         WHERE p.vendor='tachyon' AND p.model=? AND p.running_version=? AND p.sha256=? AND a.size IS NOT NULL",
    )
    .bind(&model)
    .bind(&running_version)
    .bind(&sha256)
    .fetch_optional(&store.database)
    .await
    .map_err(super::internal)?;
    let Some(target_version) = target_version else {
        return Err((
            StatusCode::CONFLICT,
            Json(
                serde_json::json!({"detail":"No exact firmware approval matches the stored device version."}),
            ),
        ));
    };
    let active: bool = sqlx::query_scalar(
        "SELECT EXISTS(SELECT 1 FROM firmware_rollout_devices d JOIN firmware_rollouts r ON r.id=d.rollout_id \
         WHERE d.device_id=? AND d.status IN ('pending','in_flight') AND r.status IN ('queued','running'))",
    )
    .bind(device_id)
    .fetch_one(&store.database)
    .await
    .map_err(super::internal)?;
    if active {
        return Err((
            StatusCode::CONFLICT,
            Json(
                serde_json::json!({"detail":"Device is already part of an active firmware rollout."}),
            ),
        ));
    }
    let window_key = sqlx::query_scalar::<_, String>("SELECT strftime('%Y-%m-%d', 'now')")
        .fetch_one(&store.database)
        .await
        .map_err(super::internal)?;
    Ok(Json(AttemptPreview {
        plan_digest: super::plan_digest(
            device_id,
            &sha256,
            &model,
            &running_version,
            &target_version,
        ),
        window_key,
        model,
        running_version,
        target_version,
    }))
}
