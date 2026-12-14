use axum::{
    Extension, Json,
    extract::{Path as UrlPath, State},
    http::StatusCode,
};
use jiff::Timestamp;
use serde::Deserialize;
use serde_json::{Value, json};

use crate::auth::Admin;

use super::super::{
    Store,
    attempt::State as AttemptState,
    dispatch::{self, CreateAttempt},
};
use super::present::{api_error, audit, grant_is_active, rollout_error, view};
use super::{
    Decision, Evidence, Kind, Status, Target, cancel, create_scheduled, load, next_dispatch,
    not_yet_open, record_result, resume,
};

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct CreateRollout {
    sha256: String,
    device_ids: Vec<i64>,
    #[serde(default)]
    window_key: String,
    #[serde(default)]
    cutoff_utc_ms: i64,
    ramp_ordinal: i64,
    #[serde(default)]
    scheduled: bool,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct ResumeRequest {
    resume_key: String,
}

#[derive(Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct StepRequest {
    max_concurrent: Option<usize>,
}

#[expect(
    clippy::too_many_lines,
    reason = "Keep rollout membership checks and durable creation in one request flow"
)]
pub(crate) async fn create_rollout(
    State(store): State<Store>,
    Extension(admin): Extension<Admin>,
    Json(input): Json<CreateRollout>,
) -> Result<(StatusCode, Json<Value>), (StatusCode, Json<Value>)> {
    let now_utc_ms = Timestamp::now().as_millisecond();
    // Scheduled rollouts ignore caller window values; the server resolves
    // the window from settings. Manual rollouts keep the existing contract.
    let resolved = if input.scheduled {
        match super::schedule::resolve_next(&store.database, now_utc_ms, Some(input.ramp_ordinal))
            .await
        {
            Ok(window)
                if window.start_utc_ms < window.cutoff_utc_ms
                    && now_utc_ms < window.cutoff_utc_ms =>
            {
                Some(window)
            }
            Ok(_) => {
                return Err(api_error(
                    StatusCode::CONFLICT,
                    "Scheduled maintenance window has expired.",
                ));
            }
            Err(error) => {
                return Err(api_error(StatusCode::CONFLICT, error.message()));
            }
        }
    } else {
        None
    };
    if input.sha256.len() != 64
        || !input
            .sha256
            .bytes()
            .all(|byte| byte.is_ascii_hexdigit() && !byte.is_ascii_uppercase())
        || input.device_ids.is_empty()
        || input.device_ids.iter().any(|id| *id <= 0)
        || resolved.is_none()
            && (input.cutoff_utc_ms <= now_utc_ms
                || input.window_key.trim().is_empty()
                || input.window_key.chars().count() > 200)
        || input.ramp_ordinal <= 0
    {
        return Err(api_error(
            StatusCode::BAD_REQUEST,
            "Invalid firmware rollout request.",
        ));
    }
    let (window_key, cutoff_utc_ms, start_utc_ms) = match &resolved {
        Some(window) => (
            window.window_key.clone(),
            window.cutoff_utc_ms,
            Some(window.start_utc_ms),
        ),
        None => (input.window_key.clone(), input.cutoff_utc_ms, None),
    };
    let mut requested = input.device_ids.clone();
    requested.sort_unstable();
    requested.dedup();
    if requested.len() != input.device_ids.len() {
        return Err(api_error(
            StatusCode::BAD_REQUEST,
            "Device IDs must be unique.",
        ));
    }
    let approvals = sqlx::query_as::<_, (String, String, String, String)>(
        "SELECT vendor, model, sha256, target_version FROM firmware_approvals \
         WHERE vendor='tachyon' COLLATE NOCASE AND sha256=? ORDER BY model, target_version",
    )
    .bind(&input.sha256)
    .fetch_all(&store.database)
    .await
    .map_err(|_| {
        api_error(
            StatusCode::INTERNAL_SERVER_ERROR,
            "Firmware approval lookup failed.",
        )
    })?;
    let artifact = super::super::Artifact::find(&store.database, &input.sha256)
        .await
        .map_err(|_| {
            api_error(
                StatusCode::INTERNAL_SERVER_ERROR,
                "Firmware artifact lookup failed.",
            )
        })?
        .ok_or_else(|| {
            api_error(
                StatusCode::CONFLICT,
                "Approved firmware artifact is unavailable.",
            )
        })?;
    if !store
        .intact(&input.sha256, artifact.size)
        .await
        .map_err(|_| {
            api_error(
                StatusCode::INTERNAL_SERVER_ERROR,
                "Firmware artifact verification failed.",
            )
        })?
    {
        return Err(api_error(
            StatusCode::CONFLICT,
            "Approved firmware artifact is unavailable.",
        ));
    }
    let evidence = approvals
        .into_iter()
        .map(|(vendor, model, sha256, target_version)| Evidence {
            vendor,
            model,
            sha256,
            target_version,
        })
        .collect::<Vec<_>>();
    let mut targets = Vec::with_capacity(requested.len());
    for device_id in requested {
        let device = sqlx::query_as::<
            _,
            (
                i64,
                String,
                String,
                String,
                Option<String>,
                Option<String>,
                Option<String>,
                Option<Vec<u8>>,
            ),
        >(
            "SELECT d.site_id, d.ip, d.role, d.model, d.firmware_version, d.verified_serial, \
                    parent.ip, d.pinned_fingerprint \
             FROM devices d LEFT JOIN devices parent ON parent.id=d.parent_device_id \
             WHERE d.id=? AND d.vendor='tachyon' COLLATE NOCASE",
        )
        .bind(device_id)
        .fetch_optional(&store.database)
        .await
        .map_err(|_| api_error(StatusCode::INTERNAL_SERVER_ERROR, "Device lookup failed."))?
        .ok_or_else(|| {
            api_error(
                StatusCode::CONFLICT,
                "A rollout device is not an approved Tachyon device.",
            )
        })?;
        let (site_id, ip, role, model, running, serial, parent_ip, pin) = device;
        if serial.as_deref().is_none_or(str::is_empty)
            || pin.as_deref().is_none_or(|bytes| bytes.len() != 32)
        {
            return Err(api_error(
                StatusCode::CONFLICT,
                "A rollout device lacks verified identity or an approved TLS pin.",
            ));
        }
        let running = running
            .filter(|value| !value.trim().is_empty())
            .ok_or_else(|| {
                api_error(
                    StatusCode::CONFLICT,
                    "A rollout device has no verified running firmware version.",
                )
            })?;
        let target_versions = sqlx::query_scalar::<_, String>(
            "SELECT target_version FROM firmware_approvals \
             WHERE vendor='tachyon' COLLATE NOCASE AND model=? AND sha256=? AND running_version=?",
        )
        .bind(&model)
        .bind(&input.sha256)
        .bind(&running)
        .fetch_all(&store.database)
        .await
        .map_err(|_| {
            api_error(
                StatusCode::INTERNAL_SERVER_ERROR,
                "Firmware approval lookup failed.",
            )
        })?;
        if target_versions.len() != 1 {
            return Err(api_error(
                StatusCode::CONFLICT,
                "No unique firmware approval matches a rollout device.",
            ));
        }
        let kind = match role.as_str() {
            "cpe" => Kind::Cpe,
            "ap" => Kind::Ap,
            "switch" => Kind::Switch,
            _ => {
                return Err(api_error(
                    StatusCode::CONFLICT,
                    "A rollout device has an unsupported role.",
                ));
            }
        };
        targets.push(Target {
            device_id,
            site_id,
            kind,
            ip: ip.parse().map_err(|_| {
                api_error(
                    StatusCode::CONFLICT,
                    "A rollout device has an invalid address.",
                )
            })?,
            parent_ip: parent_ip
                .map(|value| value.parse())
                .transpose()
                .map_err(|_| {
                    api_error(
                        StatusCode::CONFLICT,
                        "A rollout parent has an invalid address.",
                    )
                })?,
            family: "tachyon".into(),
            vendor: "tachyon".into(),
            model,
            sha256: input.sha256.clone(),
            starting_version: running,
            version: target_versions[0].clone(),
        });
    }
    let id = create_scheduled(
        &store.database,
        &window_key,
        cutoff_utc_ms,
        input.ramp_ordinal,
        input.scheduled,
        start_utc_ms,
        &evidence,
        &HashSet::new(),
        targets,
    )
    .await
    .map_err(|error| rollout_error(&error))?;
    let mut tx = store
        .database
        .begin_with("BEGIN IMMEDIATE")
        .await
        .map_err(|_| {
            api_error(
                StatusCode::INTERNAL_SERVER_ERROR,
                "Firmware rollout audit failed.",
            )
        })?;
    admin
        .record(&mut tx, "firmware.rollout.created", id)
        .await
        .map_err(|_| {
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
    let rollout = load(&store.database, id)
        .await
        .map_err(|error| rollout_error(&error))?;
    Ok((
        StatusCode::CREATED,
        Json(view(&store.database, &rollout).await?),
    ))
}

pub(crate) async fn list_rollouts(
    State(store): State<Store>,
    Extension(_admin): Extension<Admin>,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    let rows = sqlx::query_as::<_, (i64, String, String, String, Option<String>, String, i64, Option<i64>, i64)>(
        "SELECT id, status, plan_digest, window_key, held_reason, created_at, scheduled, start_utc_ms, cutoff_utc_ms \
         FROM firmware_rollouts ORDER BY id DESC LIMIT 25",
    )
    .fetch_all(&store.database)
    .await
    .map_err(|_| {
        api_error(
            StatusCode::INTERNAL_SERVER_ERROR,
            "Firmware rollout list failed.",
        )
    })?;
    let rollouts: Vec<Value> = rows
        .into_iter()
        .map(
            |(
                id,
                status,
                plan_digest,
                window_key,
                held_reason,
                created_at,
                scheduled,
                start_utc_ms,
                cutoff_utc_ms,
            )| {
                json!({
                    "id": id,
                    "status": status,
                    "plan_digest": plan_digest,
                    "window_key": window_key,
                    "held_reason": held_reason,
                    "created_at": created_at,
                    "scheduled": scheduled != 0,
                    "start_utc_ms": start_utc_ms,
                    "cutoff_utc_ms": cutoff_utc_ms,
                })
            },
        )
        .collect();
    Ok(Json(json!({ "rollouts": rollouts })))
}

pub(crate) async fn get_rollout(
    State(store): State<Store>,
    Extension(_admin): Extension<Admin>,
    UrlPath(id): UrlPath<i64>,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    let rollout = load(&store.database, id)
        .await
        .map_err(|error| rollout_error(&error))?;
    Ok(Json(view(&store.database, &rollout).await?))
}

pub(crate) async fn resume_rollout(
    State(store): State<Store>,
    Extension(admin): Extension<Admin>,
    UrlPath(id): UrlPath<i64>,
    Json(input): Json<ResumeRequest>,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    let rollout = resume(&store.database, id, &input.resume_key)
        .await
        .map_err(|error| rollout_error(&error))?;
    audit(&store.database, &admin, "firmware.rollout.resumed", id).await?;
    Ok(Json(view(&store.database, &rollout).await?))
}

pub(crate) async fn cancel_rollout(
    State(store): State<Store>,
    Extension(admin): Extension<Admin>,
    UrlPath(id): UrlPath<i64>,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    let rollout = cancel(&store.database, id)
        .await
        .map_err(|error| rollout_error(&error))?;
    audit(&store.database, &admin, "firmware.rollout.cancelled", id).await?;
    Ok(Json(view(&store.database, &rollout).await?))
}

pub(crate) async fn step_rollout(
    State(store): State<Store>,
    Extension(admin): Extension<Admin>,
    UrlPath(id): UrlPath<i64>,
    input: Option<Json<StepRequest>>,
) -> Result<(StatusCode, Json<Value>), (StatusCode, Json<Value>)> {
    let max_concurrent = input
        .and_then(|Json(value)| value.max_concurrent)
        .unwrap_or(1);
    advance_rollout(&store, &admin, id, max_concurrent).await?;
    let rollout = load(&store.database, id)
        .await
        .map_err(|error| rollout_error(&error))?;
    Ok((StatusCode::OK, Json(view(&store.database, &rollout).await?)))
}

/// Shared single write path for HTTP step and the scheduled worker.
pub(crate) async fn advance_rollout(
    store: &Store,
    admin: &Admin,
    id: i64,
    max_concurrent: usize,
) -> Result<(), (StatusCode, Json<Value>)> {
    if max_concurrent == 0 || max_concurrent > super::batch::MAX_WAVE_CONCURRENCY {
        return Err(api_error(
            StatusCode::BAD_REQUEST,
            "Invalid max_concurrent.",
        ));
    }
    let (admission, mut response) = tokio::sync::mpsc::channel(1);
    let task_store = store.clone();
    if !store.cleanup.spawn_step(id, async move {
        let result = if max_concurrent > 1 {
            super::batch::execute_wave(&task_store, &admin, id, max_concurrent, &admission).await
        } else {
            step(&task_store, &admin, id, &admission).await
        };
        if let Err((status, _)) = &result {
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

#[expect(
    clippy::too_many_lines,
    reason = "Keep rollout admission, durable head selection and dispatch result handling together"
)]
async fn step(
    store: &Store,
    admin: &Admin,
    id: i64,
    admission: &dispatch::Admission,
) -> Result<(), (StatusCode, Json<Value>)> {
    let rollout = load(&store.database, id)
        .await
        .map_err(|error| rollout_error(&error))?;
    if matches!(
        rollout.status,
        Status::Complete | Status::Cancelled | Status::Held
    ) {
        return Err(api_error(
            StatusCode::CONFLICT,
            "This rollout cannot advance in its current state.",
        ));
    }
    let stopped = sqlx::query_scalar::<_, bool>(
        "SELECT stopped_at IS NOT NULL FROM config_stop WHERE singleton=1",
    )
    .fetch_one(&store.database)
    .await
    .map_err(|_| {
        api_error(
            StatusCode::INTERNAL_SERVER_ERROR,
            "Global Stop state is unavailable.",
        )
    })?;
    let now_utc_ms = Timestamp::now().as_millisecond();
    if not_yet_open(&rollout, now_utc_ms) {
        return Err(api_error(
            StatusCode::CONFLICT,
            "Scheduled maintenance window has not opened yet.",
        ));
    }
    if !stopped && now_utc_ms >= rollout.cutoff_utc_ms {
        next_dispatch(&store.database, id, now_utc_ms, false, false)
            .await
            .map_err(|error| rollout_error(&error))?;
        audit(&store.database, admin, "firmware.rollout.step", id).await?;
        return Ok(());
    }
    if !stopped && !grant_is_active(&store.database, &rollout).await? {
        return Err(api_error(
            StatusCode::CONFLICT,
            "A valid hardware YubiKey grant is required for this rollout and window.",
        ));
    }
    let eligible = if stopped {
        false
    } else if let Some((head_id, sha256, starting_version, target_version)) =
        sqlx::query_as::<_, (i64, String, String, String)>(
            "SELECT device_id, artifact_sha256, starting_version, target_version \
             FROM firmware_rollout_devices \
             WHERE rollout_id=? AND status!='succeeded' ORDER BY position LIMIT 1",
        )
        .bind(id)
        .fetch_optional(&store.database)
        .await
        .map_err(|_| {
            api_error(
                StatusCode::INTERNAL_SERVER_ERROR,
                "Rollout head could not be loaded.",
            )
        })?
    {
        dispatch::head_is_eligible(store, head_id, &sha256, &starting_version, &target_version)
            .await
    } else {
        true
    };
    let decision = next_dispatch(&store.database, id, now_utc_ms, stopped, eligible)
        .await
        .map_err(|error| rollout_error(&error))?;
    if let Decision::Dispatch { device_id } = decision {
        let (sha256, starting_version, target_version) = sqlx::query_as::<_, (String, String, String)>(
            "SELECT artifact_sha256, starting_version, target_version \
             FROM firmware_rollout_devices WHERE rollout_id=? AND device_id=? AND status='in_flight'",
        )
        .bind(id)
        .bind(device_id)
        .fetch_one(&store.database)
        .await
        .map_err(|_| api_error(StatusCode::INTERNAL_SERVER_ERROR, "Rollout head could not be loaded."))?;
        let input = CreateAttempt {
            device_id,
            sha256,
            window_key: Some(rollout.window_key.clone()),
        };
        let attempt = dispatch::create_rollout_attempt(
            store.clone(),
            admin.clone(),
            input,
            dispatch::RolloutArm {
                plan_digest: rollout.plan_digest.clone(),
                rollout_id: id,
                first_step: rollout.status == Status::Queued,
                starting_version,
                target_version,
            },
            admission,
        )
        .await;
        match attempt {
            Ok(attempt) => {
                let succeeded = attempt.state == AttemptState::Succeeded;
                let reason = attempt
                    .outcome
                    .as_deref()
                    .or_else(|| Some(attempt.state.as_str()));
                record_result(
                    &store.database,
                    id,
                    device_id,
                    Some(attempt.id),
                    succeeded,
                    reason,
                )
                .await
                .map_err(|error| rollout_error(&error))?;
            }
            Err((status, body)) => {
                let reason = body
                    .0
                    .get("detail")
                    .and_then(Value::as_str)
                    .unwrap_or("dispatch_failed");
                record_result(&store.database, id, device_id, None, false, Some(reason))
                    .await
                    .map_err(|error| rollout_error(&error))?;
                audit(&store.database, admin, "firmware.rollout.step", id).await?;
                return Err((status, body));
            }
        }
    }
    audit(&store.database, admin, "firmware.rollout.step", id).await?;
    Ok(())
}

use std::collections::HashSet;

#[cfg(test)]
mod tests {
    use super::super::persistence::create;
    use super::*;
    use crate::{auth::Admin, bootstrap::storage::Database, recovery::SecretStore};
    use axum::{Router, ServiceExt, body::Body, extract::Request, routing::get};
    use std::{convert::Infallible, net::IpAddr, str::FromStr};

    async fn send(
        mut app: impl ServiceExt<Request, Response = axum::response::Response, Error = Infallible>,
        request: Request,
    ) -> axum::response::Response {
        app.call(request).await.unwrap()
    }

    #[tokio::test]
    async fn list_rollouts_returns_created_rollouts() {
        let root = tempfile::tempdir().unwrap();
        let db_path = root.path().join("data/manager.db");
        let database = Database::open(&db_path).await.unwrap();
        let recovery = SecretStore::open(
            database.pool().clone(),
            root.path().join("keys"),
            root.path().join("backups"),
        )
        .await
        .unwrap();
        let store = Store::open(recovery, &db_path).await.unwrap();
        sqlx::query(
            "INSERT INTO firmware_artifacts (sha256, filename, size) VALUES (?, 'test.bin', 1)",
        )
        .bind("a".repeat(64))
        .execute(&store.database)
        .await
        .unwrap();
        let evidence = vec![Evidence {
            vendor: "tachyon".into(),
            model: "TNA-301".into(),
            sha256: "a".repeat(64),
            target_version: "1.15.1.55177".into(),
        }];
        let target = Target {
            device_id: 1,
            site_id: 1,
            kind: Kind::Cpe,
            ip: IpAddr::from_str("192.0.2.10").unwrap(),
            parent_ip: None,
            family: "tna-30x".into(),
            vendor: "tachyon".into(),
            model: "TNA-301".into(),
            sha256: "a".repeat(64),
            starting_version: "1.15.0.55170".into(),
            version: "1.15.1.55177".into(),
        };
        let id = create(
            &store.database,
            "2099-01-01",
            9_999_999_999_999,
            1,
            &evidence,
            &HashSet::new(),
            vec![target],
        )
        .await
        .unwrap();
        let app: Router = Router::new()
            .route("/api/firmware/rollouts", get(list_rollouts))
            .layer(axum::Extension(Admin::for_test()))
            .with_state(store);
        let request = Request::get("/api/firmware/rollouts")
            .body(Body::empty())
            .unwrap();
        let response = send(app, request).await;
        assert_eq!(response.status(), StatusCode::OK);
        let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        let body: Value = serde_json::from_slice(&bytes).unwrap();
        let rollouts = body["rollouts"].as_array().unwrap();
        assert_eq!(rollouts.len(), 1);
        assert_eq!(rollouts[0]["id"].as_i64().unwrap(), id);
        assert_eq!(rollouts[0]["status"].as_str().unwrap(), "queued");
        assert_eq!(rollouts[0]["window_key"].as_str().unwrap(), "2099-01-01");
        assert_eq!(rollouts[0]["plan_digest"].as_str().unwrap().len(), 64);
        assert!(rollouts[0]["held_reason"].is_null());
        assert_ne!(rollouts[0]["created_at"].as_str().unwrap(), "");
    }
}
