use axum::{
    Extension, Json,
    extract::{Path as UrlPath, State},
    http::{StatusCode, Uri},
};
use jiff::Timestamp;
use serde::Deserialize;
use serde_json::{Value, json};

use crate::auth::Admin;

use super::super::{
    Store,
    attempt::{Attempt, State as AttemptState},
    dispatch::{self, CreateAttempt},
    eligibility::has_attempt_driver,
};
use super::present::{api_error, audit, grant_is_active, rollout_error, view};
use super::{
    ARTIFACTS_NOT_READY, Decision, Evidence, Kind, Status, Target, cancel, decide, load,
    next_dispatch, not_yet_open, persistence, record_result, resume,
};

mod advance;
mod artifacts;
pub(crate) use advance::advance_rollout;
pub(in crate::firmware) use artifacts::plan_artifacts_ready;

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
         WHERE sha256=? ORDER BY model, target_version",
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
        .filter(|(vendor, _, _, _)| has_attempt_driver(vendor))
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
                String,
                Option<String>,
                Option<String>,
                Option<String>,
                Option<Vec<u8>>,
                Option<i64>, Option<String>,
            ),
        >(
            "SELECT d.site_id, d.ip, d.role, d.model, lower(d.vendor), d.firmware_version, d.verified_serial, \
                    parent.ip, d.pinned_fingerprint, z.snooze_until, z.snooze_reason \
             FROM devices d LEFT JOIN devices parent ON parent.id=d.parent_device_id \
             LEFT JOIN active_firmware_snoozes z ON z.device_id=d.id WHERE d.id=?",
        )
        .bind(device_id)
        .fetch_optional(&store.database)
        .await
        .map_err(|_| api_error(StatusCode::INTERNAL_SERVER_ERROR, "Device lookup failed."))?
        .ok_or_else(|| api_error(StatusCode::CONFLICT, "Rollout device not found."))?;
        let (site_id, ip, role, model, vendor, running, serial, parent_ip, pin, until, reason) =
            device;
        if let Some(until) = until {
            return Err(api_error(
                StatusCode::CONFLICT,
                &super::snooze_label(until, reason.as_deref()),
            ));
        }
        if !has_attempt_driver(&vendor) {
            return Err(api_error(
                StatusCode::CONFLICT,
                "A rollout device vendor has no enabled firmware driver.",
            ));
        }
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
             WHERE vendor=? COLLATE NOCASE AND model=? AND sha256=? AND running_version=?",
        )
        .bind(&vendor)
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
            family: dispatch::family_for(&vendor, &model).into(),
            vendor,
            model,
            sha256: input.sha256.clone(),
            starting_version: running,
            version: target_versions[0].clone(),
        });
    }
    let mut tx = super::present::begin_admission(&store, input.scheduled).await?;
    if input.scheduled
        && let Some(reason) = super::cadence::explicit_plan(&mut tx, &targets, &store)
            .await
            .map_err(|error| rollout_error(&error.into()))?
    {
        return Err(api_error(StatusCode::CONFLICT, &reason));
    }
    let bench = input.scheduled && store.dev_firmware_bench;
    if bench {
        super::auto::require_clear_failure(&mut tx, &window_key).await?;
    }
    let id = persistence::insert(
        &mut tx,
        &window_key,
        cutoff_utc_ms,
        input.ramp_ordinal,
        input.scheduled,
        start_utc_ms,
        &evidence,
        &HashSet::new(),
        targets,
        bench,
    )
    .await
    .map_err(|error| rollout_error(&error))?;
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
    let rollouts = super::present::recent(&store.database).await.map_err(|_| {
        api_error(
            StatusCode::INTERNAL_SERVER_ERROR,
            "Firmware rollout list failed.",
        )
    })?;
    let now = Timestamp::now().as_millisecond();
    let work = super::present::work(&store.database, now).await?;
    Ok(Json(
        json!({ "rollouts": rollouts, "work": work, "now_ms": now }),
    ))
}

pub(crate) async fn get_rollout(
    State(store): State<Store>,
    Extension(_admin): Extension<Admin>,
    UrlPath(id): UrlPath<i64>,
    uri: Uri,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    let rollout = load(&store.database, id)
        .await
        .map_err(|error| rollout_error(&error))?;
    let evidence = uri
        .query()
        .is_some_and(|query| query.split('&').any(|pair| pair == "include_evidence=true"));
    Ok(Json(
        super::present::view_with_evidence(&store.database, &rollout, evidence).await?,
    ))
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
    let status = if rollout.status == Status::Running {
        StatusCode::ACCEPTED
    } else {
        StatusCode::OK
    };
    Ok((status, Json(view(&store.database, &rollout).await?)))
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
    if !stopped && rollout.scheduled {
        super::present::check_dispatch_weather(store).await?;
    }
    let checked = if stopped {
        Ok(())
    } else if rollout.status == Status::Queued && !plan_artifacts_ready(store, &rollout).await {
        Err(ARTIFACTS_NOT_READY.to_owned())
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
        dispatch::check_head(
            store,
            id,
            head_id,
            &sha256,
            &starting_version,
            &target_version,
        )
        .await
    } else {
        Ok(())
    };
    let now_utc_ms = Timestamp::now().as_millisecond();
    let rejection = checked.as_ref().err().map(String::as_str);
    let decision = decide(&store.database, id, now_utc_ms, stopped, rejection)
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
        finish_step(
            &store.database,
            admin,
            id,
            device_id,
            rollout.status == Status::Queued,
            attempt,
        )
        .await
    } else {
        audit(&store.database, admin, "firmware.rollout.step", id).await
    }
}

async fn finish_step(
    db: &sqlx::SqlitePool,
    admin: &Admin,
    id: i64,
    device_id: i64,
    first_step: bool,
    result: Result<Attempt, (StatusCode, Json<Value>)>,
) -> Result<(), (StatusCode, Json<Value>)> {
    match result {
        Ok(attempt) => {
            let succeeded = attempt.state == AttemptState::Succeeded;
            let reason = attempt
                .outcome
                .as_deref()
                .or_else(|| Some(attempt.state.as_str()));
            record_result(db, id, device_id, Some(attempt.id), succeeded, reason)
                .await
                .map_err(|error| rollout_error(&error))?;
        }
        Err((status, body)) => {
            if body.0["weather_hold"].as_bool() == Some(true) {
                persistence::release_weather_claim(db, id, device_id, first_step)
                    .await
                    .map_err(|error| rollout_error(&error))?;
            } else {
                let reason = body.0["detail"].as_str().unwrap_or("dispatch_failed");
                record_result(db, id, device_id, None, false, Some(reason))
                    .await
                    .map_err(|error| rollout_error(&error))?;
            }
            audit(db, admin, "firmware.rollout.step", id).await?;
            return Err((status, body));
        }
    }
    audit(db, admin, "firmware.rollout.step", id).await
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
    async fn step_weather_hold_requeues_the_first_serial_claim() {
        let db = sqlx::SqlitePool::connect("sqlite::memory:").await.unwrap();
        crate::bootstrap::storage::MIGRATIONS
            .run(&db)
            .await
            .unwrap();
        let id = create(
            &db,
            "weather-hold",
            9_999_999_999_999,
            1,
            &[Evidence {
                vendor: "tachyon".into(),
                model: "TNA-301".into(),
                sha256: "a".repeat(64),
                target_version: "1.15.1.55177".into(),
            }],
            &HashSet::new(),
            vec![Target {
                device_id: 1,
                site_id: 1,
                kind: Kind::Cpe,
                ip: [192, 0, 2, 10].into(),
                parent_ip: None,
                family: "tna-30x".into(),
                vendor: "tachyon".into(),
                model: "TNA-301".into(),
                sha256: "a".repeat(64),
                starting_version: "1.15.0.55170".into(),
                version: "1.15.1.55177".into(),
            }],
        )
        .await
        .unwrap();
        let dispatch = Decision::Dispatch { device_id: 1 };
        assert_eq!(
            next_dispatch(&db, id, 1, false, true).await.unwrap(),
            dispatch
        );
        let weather = {
            let mut conn = db.acquire().await.unwrap();
            sqlx::query("INSERT INTO settings VALUES ('weather_check_enabled','true'), ('zip_code','00501')")
                .execute(&mut *conn)
                .await
                .unwrap();
            dispatch::require_weather(&crate::weather::Guard::default(), &mut conn).await
        };
        let error = finish_step(
            &db,
            &Admin::for_test(),
            id,
            1,
            true,
            Err(weather.unwrap_err()),
        )
        .await
        .unwrap_err();
        assert_eq!(error.0, StatusCode::CONFLICT);
        assert_eq!(error.1.0["weather_hold"], true);
        let rollout = load(&db, id).await.unwrap();
        assert_eq!(rollout.status, Status::Queued);
        assert_eq!(rollout.held_reason, None);
        assert_eq!(
            next_dispatch(&db, id, 2, false, true).await.unwrap(),
            dispatch
        );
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
        assert_eq!(rollouts[0]["total"], 1);
        assert_eq!(rollouts[0]["verified"], 0);
        assert_eq!(rollouts[0]["failed"], 0);
        assert_eq!(rollouts[0]["family"], "tna-30x");
        assert_eq!(rollouts[0]["target_version"], "1.15.1.55177");
        assert!(rollouts[0]["first_attempt_at"].is_null());
        assert!(rollouts[0]["held_reason"].is_null());
        assert_ne!(rollouts[0]["created_at"].as_str().unwrap(), "");
    }
}

#[cfg(test)]
#[path = "web/dev_bench_tests.rs"]
mod dev_bench_tests;
