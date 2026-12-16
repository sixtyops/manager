//! Production Tachyon dispatch and HTTP entry points for firmware attempts.

use std::{
    net::SocketAddr,
    sync::{Mutex, atomic::AtomicBool},
    time::Duration,
};

use axum::{
    Extension, Json,
    extract::{Path as UrlPath, State},
    http::StatusCode,
};
use jiff::Timestamp;
use serde::{Deserialize, Serialize};
use sqlx::FromRow;
use sqlx::SqlitePool;
use tokio::time::Instant;
use zeroize::Zeroizing;

use crate::{
    auth::Admin,
    read_contract::{Credential, ExpectedIdentity, Fingerprint},
};

use super::{
    Store, activate,
    attempt::{Attempt, State as AttemptState},
    stage,
};

mod driver;
mod gate;
mod pin_rotation;
mod readback;
pub(super) use readback::readback;
mod reconnect;
mod vendor;
use super::leases::{Reservation, SiteLease, wait_for_read_lease};
pub(super) use driver::head_is_eligible;
pub(crate) use driver::plan_digest;
use driver::{Preflighted, preflight_device};
use gate::{WriteGate, require_weather};
pub(super) use vendor::{family_for, protocol_allowed};

#[cfg(test)]
mod native_tests;

const DEVICE_TIMEOUT: Duration = Duration::from_secs(30);
pub(super) const STAGE_TIMEOUT: Duration = Duration::from_secs(300);

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct CreateAttempt {
    pub(super) device_id: i64,
    pub(super) sha256: String,
    pub(super) window_key: Option<String>,
}

#[derive(Serialize)]
pub(super) struct AttemptView {
    id: i64,
    state: String,
    outcome: Option<String>,
    starting_version: String,
    target_version: String,
}

#[derive(FromRow)]
struct Device {
    ip: String,
    vendor: String,
    model: String,
    role: String,
    verified_serial: Option<String>,
    pinned_fingerprint: Option<Vec<u8>>,
    secret_id: String,
    secret_version: i64,
}

#[derive(Deserialize)]
struct DeviceSecret {
    username: Zeroizing<String>,
    password: Zeroizing<String>,
}

struct Context {
    address: SocketAddr,
    vendor: String,
    pin: Fingerprint,
    expected: ExpectedIdentity,
    secret: DeviceSecret,
    secret_id: String,
    secret_version: i64,
}

impl Context {
    fn credential(&self) -> Credential<'_> {
        Credential {
            username: &self.secret.username,
            password: &self.secret.password,
        }
    }

    async fn connect(
        &self,
    ) -> Result<
        (
            crate::tachyon_reader::firmware::Session,
            crate::read_contract::Identity,
        ),
        crate::read_contract::ReadError,
    > {
        self.connect_with_timeout(DEVICE_TIMEOUT).await
    }

    async fn connect_with_timeout(
        &self,
        timeout: Duration,
    ) -> Result<
        (
            crate::tachyon_reader::firmware::Session,
            crate::read_contract::Identity,
        ),
        crate::read_contract::ReadError,
    > {
        self.connect_pinned(self.pin, timeout).await
    }
}

struct Dispatch {
    protocol: vendor::Protocol,
    database: SqlitePool,
    context: Context,
    filename: String,
    gate: WriteGate,
    stage_started: AtomicBool,
    pre_update_uptime: Mutex<Option<f64>>,
    reconnect_trust: Mutex<pin_rotation::ReconnectTrust>,
}

pub(super) type Admission =
    tokio::sync::mpsc::Sender<Result<StatusCode, (StatusCode, Json<serde_json::Value>)>>;

pub(super) async fn create_attempt(
    State(store): State<Store>,
    Extension(admin): Extension<Admin>,
    Json(input): Json<CreateAttempt>,
) -> Result<(StatusCode, Json<AttemptView>), (StatusCode, Json<serde_json::Value>)> {
    let attempt = create_attempt_inner(store, admin, input, None, None).await?;
    Ok((StatusCode::OK, Json(view(&attempt))))
}

pub(super) struct RolloutArm {
    pub plan_digest: String,
    pub rollout_id: i64,
    pub first_step: bool,
    pub starting_version: String,
    pub target_version: String,
}

pub(super) async fn create_rollout_attempt(
    store: Store,
    admin: Admin,
    input: CreateAttempt,
    arm: RolloutArm,
    admission: &Admission,
) -> Result<Attempt, (StatusCode, Json<serde_json::Value>)> {
    create_attempt_inner(store, admin, input, Some(arm), Some(admission)).await
}

#[expect(
    clippy::too_many_lines,
    reason = "Keep the approved identity and durable write boundary in one reviewable flow"
)]
async fn create_attempt_inner(
    store: Store,
    admin: Admin,
    input: CreateAttempt,
    rollout_arm: Option<RolloutArm>,
    admission: Option<&Admission>,
) -> Result<Attempt, (StatusCode, Json<serde_json::Value>)> {
    let stopped = sqlx::query_scalar::<_, bool>(
        "SELECT stopped_at IS NOT NULL FROM config_stop WHERE singleton=1",
    )
    .fetch_one(&store.database)
    .await
    .map_err(internal)?;
    if stopped {
        return Err((
            StatusCode::CONFLICT,
            Json(serde_json::json!({"detail":"Configuration writes are stopped."})),
        ));
    }
    if input.device_id <= 0
        || input.sha256.len() != 64
        || !input
            .sha256
            .bytes()
            .all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase())
    {
        return Err((
            StatusCode::BAD_REQUEST,
            Json(serde_json::json!({"detail":"Invalid device or SHA-256."})),
        ));
    }
    let window_key = match input.window_key {
        Some(key) if key.trim().is_empty() || key.chars().count() > 200 => {
            return Err((
                StatusCode::BAD_REQUEST,
                Json(serde_json::json!({"detail":"Invalid maintenance window."})),
            ));
        }
        Some(key) => key,
        None => sqlx::query_scalar::<_, String>("SELECT strftime('%Y-%m-%d', 'now')")
            .fetch_one(&store.database)
            .await
            .map_err(internal)?,
    };
    let frozen = rollout_arm
        .as_ref()
        .map(|arm| (arm.starting_version.as_str(), arm.target_version.as_str()));
    let Preflighted {
        context,
        protocol,
        fresh,
        model,
        firmware,
        observed_at,
        filename,
        target_version,
        path,
    } = preflight_device(&store, input.device_id, &input.sha256, frozen).await?;
    let attempt_plan_digest = plan_digest(
        input.device_id,
        &input.sha256,
        &model,
        &firmware,
        &target_version,
    );
    let config_export = context.snapshot().await.map_err(|_| {
        (
            StatusCode::CONFLICT,
            Json(serde_json::json!({"detail":"Pre-update config snapshot failed."})),
        )
    })?;
    let retry_until = Instant::now() + Duration::from_secs(12);
    let (id, grant_id, rollout_bounds, lease) = loop {
        let mut tx = store
            .database
            .begin_with("BEGIN IMMEDIATE")
            .await
            .map_err(internal)?;
        let stopped = sqlx::query_scalar::<_, bool>(
            "SELECT stopped_at IS NOT NULL FROM config_stop WHERE singleton=1",
        )
        .fetch_one(&mut *tx)
        .await
        .map_err(internal)?;
        if stopped {
            return Err((
                StatusCode::CONFLICT,
                Json(serde_json::json!({"detail":"Configuration writes are stopped."})),
            ));
        }
        let now_ms = Timestamp::now().as_millisecond();
        let mut rollout_bounds: Option<(Option<i64>, i64)> = None;
        if let Some(arm) = rollout_arm.as_ref() {
            let (status, db_plan_digest, db_window_key, scheduled, start_utc_ms, cutoff_utc_ms): (
                String,
                String,
                String,
                i64,
                Option<i64>,
                i64,
            ) = sqlx::query_as(
                "SELECT status, plan_digest, window_key, scheduled, start_utc_ms, cutoff_utc_ms \
             FROM firmware_rollouts WHERE id=?",
            )
            .bind(arm.rollout_id)
            .fetch_one(&mut *tx)
            .await
            .map_err(internal)?;
            if status != "running"
                || db_plan_digest != arm.plan_digest
                || db_window_key != window_key
            {
                let _ = tx.rollback().await;
                return Err((
                    StatusCode::CONFLICT,
                    Json(
                        serde_json::json!({"detail":"Rollout is not running for this plan and window."}),
                    ),
                ));
            }
            if scheduled != 0 && start_utc_ms.is_none() {
                let _ = tx.rollback().await;
                return Err((
                    StatusCode::CONFLICT,
                    Json(
                        serde_json::json!({"detail":"Scheduled maintenance window has not opened yet."}),
                    ),
                ));
            }
            if start_utc_ms.is_some_and(|start| now_ms < start) {
                let _ = tx.rollback().await;
                return Err((
                    StatusCode::CONFLICT,
                    Json(
                        serde_json::json!({"detail":"Scheduled maintenance window has not opened yet."}),
                    ),
                ));
            }
            if now_ms >= cutoff_utc_ms {
                let _ = tx.rollback().await;
                return Err((
                    StatusCode::CONFLICT,
                    Json(
                        serde_json::json!({"detail":"The rollout maintenance window cutoff has passed."}),
                    ),
                ));
            }
            if scheduled != 0 {
                require_weather(&store.weather, &mut tx).await?;
            }
            rollout_bounds = Some((start_utc_ms, cutoff_utc_ms));
        } else {
            let in_active_rollout = sqlx::query_scalar::<_, bool>(
                "SELECT EXISTS(SELECT 1 FROM firmware_rollout_devices d \
             JOIN firmware_rollouts r ON r.id = d.rollout_id \
             WHERE d.device_id = ? AND d.status IN ('pending', 'in_flight') \
               AND r.status IN ('queued', 'running'))",
            )
            .bind(input.device_id)
            .fetch_one(&mut *tx)
            .await
            .map_err(internal)?;
            if in_active_rollout {
                let _ = tx.rollback().await;
                return Err((
                    StatusCode::CONFLICT,
                    Json(
                        serde_json::json!({"detail":"Device is already part of an active firmware rollout."}),
                    ),
                ));
            }
        }
        if store
            .recovery
            .save_config_snapshot(&mut tx, input.device_id, now_ms, config_export.clone())
            .await
            .is_err()
        {
            let _ = tx.rollback().await;
            return Err((
                StatusCode::CONFLICT,
                Json(serde_json::json!({"detail":"Pre-update config snapshot failed."})),
            ));
        }
        let grant_id = if let Some(arm) = rollout_arm.as_ref() {
            let grant = crate::arming::bind_dispatch_grant(
                &mut tx,
                &arm.plan_digest,
                &window_key,
                crate::arming::DispatchJobKind::FirmwareRollout,
                arm.rollout_id,
                arm.first_step,
            )
            .await;
            let (grant_id, consumed) = match grant {
                Ok(value) => value,
                Err(crate::arming::ArmingError::Rejected) => {
                    let _ = tx.rollback().await;
                    return Err((
                        StatusCode::CONFLICT,
                        Json(
                            serde_json::json!({"detail":"A valid hardware YubiKey grant is required for this rollout and window."}),
                        ),
                    ));
                }
                Err(crate::arming::ArmingError::Storage(_)) => {
                    return Err(internal(sqlx::Error::RowNotFound));
                }
            };
            if consumed {
                admin
                    .record_consumed_grant(&mut tx, grant_id)
                    .await
                    .map_err(|_| internal(sqlx::Error::RowNotFound))?;
            }
            grant_id
        } else {
            let grant_id = match crate::arming::consume_fresh_grant(
                &mut tx,
                &attempt_plan_digest,
                &window_key,
            )
            .await
            {
                Ok(id) => id,
                Err(crate::arming::ArmingError::Rejected) => {
                    let _ = tx.rollback().await;
                    return Err((
                        StatusCode::CONFLICT,
                        Json(
                            serde_json::json!({"detail":"Hardware YubiKey arming is required for this firmware attempt."}),
                        ),
                    ));
                }
                Err(crate::arming::ArmingError::Storage(_)) => {
                    return Err(internal(sqlx::Error::RowNotFound));
                }
            };
            admin
                .record_consumed_grant(&mut tx, grant_id)
                .await
                .map_err(|_| internal(sqlx::Error::RowNotFound))?;
            grant_id
        };
        if store.dev_firmware_bench
            && matches!(context.vendor.as_str(), "ubiquiti" | "cambium")
            && !crate::arming::dev_bench_grant(&mut tx, grant_id)
                .await
                .map_err(internal)?
        {
            return Err((
                StatusCode::CONFLICT,
                Json(serde_json::json!({
                    "detail":"This firmware protocol needs a dev bench grant."
                })),
            ));
        }
        let id = sqlx::query_scalar::<_, i64>("INSERT INTO firmware_attempts(device_id,artifact_sha256,model,starting_version,target_version,state,grant_id) VALUES(?,?,?,?,?,'eligible',?)
        ON CONFLICT(device_id) WHERE state NOT IN ('succeeded','failed') DO NOTHING RETURNING id")
        .bind(input.device_id).bind(&input.sha256).bind(&model).bind(&firmware).bind(&target_version).bind(grant_id)
        .fetch_optional(&mut *tx).await.map_err(internal)?.ok_or_else(|| (
            StatusCode::CONFLICT,
            Json(serde_json::json!({"detail":"An active firmware attempt already owns this device."})),
        ))?;
        if let Some(arm) = rollout_arm.as_ref() {
            let linked = sqlx::query("UPDATE firmware_rollout_devices SET attempt_id=? WHERE rollout_id=? AND device_id=? AND status='in_flight'")
            .bind(id).bind(arm.rollout_id).bind(input.device_id).execute(&mut *tx).await.map_err(internal)?;
            if linked.rows_affected() != 1 {
                return Err((
                    StatusCode::CONFLICT,
                    Json(
                        serde_json::json!({"detail":"Rollout head changed before attempt dispatch."}),
                    ),
                ));
            }
        }
        admin
            .record(&mut tx, "firmware.attempt", id)
            .await
            .map_err(|_| internal(sqlx::Error::RowNotFound))?;
        let lease = SiteLease::reserve(
            &mut tx,
            &store.database,
            &store.cleanup,
            input.device_id,
            id,
        )
        .await
        .map_err(internal)?;
        if let Reservation::Reserved(lease) = lease {
            tx.commit().await.map_err(internal)?;
            break (id, grant_id, rollout_bounds, lease);
        }
        tx.rollback().await.map_err(internal)?;
        if wait_for_read_lease(lease, retry_until).await {
            continue;
        }
        return Err((
            StatusCode::CONFLICT,
            Json(serde_json::json!({"detail":"Firmware site is busy or unavailable."})),
        ));
    };
    if let Some(admission) = admission {
        let _ = admission.try_send(Ok(StatusCode::ACCEPTED));
    }
    let mut attempt = Attempt::load(&store.database, id)
        .await
        .map_err(|_| internal(sqlx::Error::RowNotFound))?;
    let gate = match rollout_arm.as_ref().zip(rollout_bounds) {
        Some((arm, (start_utc_ms, cutoff_utc_ms))) => WriteGate {
            plan_digest: arm.plan_digest.clone(),
            window_key: window_key.clone(),
            rollout_id: Some(arm.rollout_id),
            grant_id,
            weather: store.weather.clone(),
            weather_hold: std::sync::OnceLock::new(),
            start_utc_ms,
            cutoff_utc_ms: Some(cutoff_utc_ms),
        },
        None => WriteGate {
            plan_digest: attempt_plan_digest.clone(),
            window_key: window_key.clone(),
            rollout_id: None,
            grant_id,
            weather: store.weather.clone(),
            weather_hold: std::sync::OnceLock::new(),
            start_utc_ms: None,
            cutoff_utc_ms: None,
        },
    };
    let dispatch = Dispatch {
        protocol,
        database: store.database.clone(),
        context,
        filename,
        gate,
        stage_started: AtomicBool::new(false),
        pre_update_uptime: Mutex::new(None),
        reconnect_trust: Mutex::default(),
    };
    let stage_result = stage::stage_attempt(
        &store.database,
        &mut attempt,
        Some(&fresh),
        observed_at,
        &path,
        super::MAX_IMAGE as u64,
        &dispatch,
    )
    .await;
    if stage_result.is_err() && attempt.state == AttemptState::Eligible {
        attempt
            .transition(
                &store.database,
                AttemptState::Held,
                Some("stage_preflight_failed"),
            )
            .await
            .map_err(|_| internal(sqlx::Error::RowNotFound))?;
    }
    if stage_result.is_ok() {
        let _ =
            activate::activate_attempt(&store.database, &mut attempt, Timestamp::now(), &dispatch)
                .await;
    }
    let mut tx = store
        .database
        .begin_with("BEGIN IMMEDIATE")
        .await
        .map_err(internal)?;
    if attempt.state == AttemptState::Held && rollout_arm.is_some() {
        super::leases::clear_cancelled_holds(&mut tx)
            .await
            .map_err(internal)?;
    }
    admin
        .record(&mut tx, "firmware.attempt.completed", id)
        .await
        .map_err(|_| internal(sqlx::Error::RowNotFound))?;
    tx.commit().await.map_err(internal)?;
    let attempt = Attempt::load(&store.database, id)
        .await
        .map_err(|_| internal(sqlx::Error::RowNotFound))?;
    match attempt.state {
        AttemptState::Succeeded => lease.release(true).await.map_err(internal)?,
        AttemptState::Held | AttemptState::Failed => {
            lease.release(false).await.map_err(internal)?;
        }
        _ => return Err(internal(sqlx::Error::RowNotFound)),
    }
    Ok(attempt)
}

pub(super) async fn get_attempt(
    State(store): State<Store>,
    Extension(_admin): Extension<Admin>,
    UrlPath(id): UrlPath<i64>,
) -> Result<Json<AttemptView>, StatusCode> {
    let attempt = Attempt::load(&store.database, id)
        .await
        .map_err(|_| StatusCode::NOT_FOUND)?;
    Ok(Json(view(&attempt)))
}

fn view(attempt: &Attempt) -> AttemptView {
    AttemptView {
        id: attempt.id,
        state: attempt.state.as_str().into(),
        outcome: attempt.outcome.clone(),
        starting_version: attempt.starting_version.clone(),
        target_version: attempt.target_version.clone(),
    }
}

fn internal(_: sqlx::Error) -> (StatusCode, Json<serde_json::Value>) {
    (
        StatusCode::INTERNAL_SERVER_ERROR,
        Json(serde_json::json!({"detail":"Firmware attempt storage failed."})),
    )
}

#[cfg(test)]
mod tests {
    use super::plan_digest;

    #[test]
    fn plan_digest_uses_the_versioned_canonical_attempt() {
        assert_eq!(
            plan_digest(7, "abc", "TNA-301", "1.2.3", "1.2.4"),
            "877fcd627d6fd5ec32dd5808a4bcc2149f1287780cdce3fa43252fd0cd990247"
        );
    }
}
