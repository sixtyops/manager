//! Production Tachyon dispatch and HTTP entry points for firmware attempts.

use std::{
    net::{IpAddr, SocketAddr},
    path::Path,
    time::Duration,
};

use axum::{
    Extension, Json,
    extract::{Path as UrlPath, State},
    http::StatusCode,
    response::IntoResponse,
};
use jiff::Timestamp;
use serde::{Deserialize, Serialize};
use sqlx::FromRow;
use sqlx::SqlitePool;
use tokio::time::{Instant, sleep};
use zeroize::Zeroizing;

use crate::{
    auth::Admin,
    read_contract::{Credential, ExpectedIdentity, Fingerprint, ReadOutcome, Role, Target},
};

use super::{
    Store,
    activate::{self, ActivateDispatch, ActivateError, RunningVersion},
    attempt::{Attempt, State as AttemptState},
    eligibility::{Approval, Candidate, check_eligibility},
    stage::{self, DispatchReply, StageDispatch, StageError, StagingState},
};

const DEVICE_TIMEOUT: Duration = Duration::from_secs(30);
const RECONNECT_TIMEOUT: Duration = Duration::from_secs(300);

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct CreateAttempt {
    device_id: i64,
    sha256: String,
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
    pin: Fingerprint,
    expected: ExpectedIdentity,
    secret: DeviceSecret,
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
        crate::tachyon_reader::firmware::Session::connect(
            self.address,
            self.pin,
            &self.expected,
            &self.credential(),
            Instant::now() + DEVICE_TIMEOUT,
        )
        .await
    }
}

struct Dispatch {
    database: SqlitePool,
    context: Context,
    filename: String,
}

#[expect(
    clippy::too_many_lines,
    reason = "Keep the approved identity and durable write boundary in one reviewable flow"
)]
pub(super) async fn create_attempt(
    State(store): State<Store>,
    Extension(admin): Extension<Admin>,
    Json(input): Json<CreateAttempt>,
) -> Result<impl IntoResponse, (StatusCode, Json<serde_json::Value>)> {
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
    let device = sqlx::query_as::<_, Device>("SELECT ip, model, role, verified_serial, pinned_fingerprint, secret_id, secret_version FROM devices WHERE id=? AND vendor='tachyon' COLLATE NOCASE")
        .bind(input.device_id).fetch_optional(&store.database).await.map_err(internal)?
        .ok_or_else(|| (StatusCode::NOT_FOUND, Json(serde_json::json!({"detail":"Tachyon device not found."}))))?;
    let pin: Fingerprint = device
        .pinned_fingerprint
        .as_deref()
        .and_then(|bytes| bytes.try_into().ok())
        .ok_or_else(|| {
            (
                StatusCode::CONFLICT,
                Json(serde_json::json!({"detail":"Device has no approved TLS pin."})),
            )
        })?;
    if device.verified_serial.as_deref().is_none_or(str::is_empty) {
        return Err((
            StatusCode::CONFLICT,
            Json(serde_json::json!({"detail":"Device serial is not verified."})),
        ));
    }
    let payload = store
        .recovery
        .secret_for_poll(&device.secret_id, device.secret_version, false)
        .await
        .map_err(|_| internal(sqlx::Error::RowNotFound))?;
    let secret: DeviceSecret = serde_json::from_slice(&payload).map_err(|_| {
        (
            StatusCode::CONFLICT,
            Json(serde_json::json!({"detail":"Device credential is unavailable."})),
        )
    })?;
    let address_ip = device.ip.parse::<IpAddr>().map_err(|_| {
        (
            StatusCode::CONFLICT,
            Json(serde_json::json!({"detail":"Device address is invalid."})),
        )
    })?;
    let address = SocketAddr::new(address_ip, 443);
    let role = match device.role.as_str() {
        "ap" => Role::Ap,
        "cpe" => Role::Cpe,
        _ => {
            return Err((
                StatusCode::CONFLICT,
                Json(serde_json::json!({"detail":"Device role is invalid."})),
            ));
        }
    };
    let expected = ExpectedIdentity {
        model: device.model.clone(),
        role,
        verified_serial: device.verified_serial.clone(),
    };
    let context = Context {
        address,
        pin,
        expected,
        secret,
    };
    let credential = context.credential();
    let read_target = Target {
        address,
        approved_pin: Some(pin),
        expected: &context.expected,
        deadline: Instant::now() + DEVICE_TIMEOUT,
    };
    let fresh = crate::tachyon::poll(read_target, &credential)
        .await
        .map_err(|_| {
            (
                StatusCode::CONFLICT,
                Json(serde_json::json!({"detail":"Fresh authenticated device read failed."})),
            )
        })?;
    let ReadOutcome::Verified {
        identity,
        observed_at,
    } = &fresh
    else {
        return Err((
            StatusCode::CONFLICT,
            Json(serde_json::json!({"detail":"Device identity is not verified."})),
        ));
    };
    let (filename, size, target_version) = sqlx::query_as::<_, (String, i64, String)>("SELECT a.filename, a.size, p.target_version FROM firmware_artifacts a JOIN firmware_approvals p USING(sha256) WHERE a.sha256=? AND p.vendor='tachyon' AND p.model=? AND p.running_version=?")
        .bind(&input.sha256).bind(&identity.model).bind(&identity.firmware).fetch_optional(&store.database).await.map_err(internal)?
        .ok_or_else(|| (StatusCode::CONFLICT, Json(serde_json::json!({"detail":"No exact firmware approval matches the fresh device identity."}))))?;
    let approval = Approval {
        vendor: "tachyon".into(),
        model: identity.model.clone(),
        sha256: input.sha256.clone(),
        starting_version: identity.firmware.clone(),
        target_version: target_version.clone(),
    };
    let candidate = Candidate {
        vendor: approval.vendor.clone(),
        model: approval.model.clone(),
        sha256: approval.sha256.clone(),
        starting_version: approval.starting_version.clone(),
        target_version: approval.target_version.clone(),
    };
    check_eligibility(&approval, &candidate, Some(&fresh), Timestamp::now()).map_err(|_| {
        (
            StatusCode::CONFLICT,
            Json(serde_json::json!({"detail":"Device is not eligible for this firmware."})),
        )
    })?;
    let path = store.directory.join(&input.sha256);
    if !store
        .intact(&input.sha256, size)
        .await
        .map_err(|_| internal(sqlx::Error::RowNotFound))?
    {
        return Err((
            StatusCode::CONFLICT,
            Json(serde_json::json!({"detail":"Approved image is unavailable."})),
        ));
    }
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
    let id = sqlx::query_scalar::<_, i64>("INSERT INTO firmware_attempts(device_id,artifact_sha256,model,starting_version,target_version,state) VALUES(?,?,?,?,?,'eligible') RETURNING id")
        .bind(input.device_id).bind(&input.sha256).bind(&identity.model).bind(&identity.firmware).bind(&target_version).fetch_one(&mut *tx).await.map_err(internal)?;
    admin
        .record(&mut tx, "firmware.attempt", id)
        .await
        .map_err(|_| internal(sqlx::Error::RowNotFound))?;
    tx.commit().await.map_err(internal)?;
    let mut attempt = Attempt::load(&store.database, id)
        .await
        .map_err(|_| internal(sqlx::Error::RowNotFound))?;
    let dispatch = Dispatch {
        database: store.database.clone(),
        context,
        filename,
    };
    let stage_result = stage::stage_attempt(
        &store.database,
        &mut attempt,
        Some(&fresh),
        *observed_at,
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
    if stage_result.is_ok()
        && activate::activate_attempt(&store.database, &mut attempt, Timestamp::now(), &dispatch)
            .await
            .is_err()
    {
        // The durable engine records the hold or failure outcome.
    }
    let mut tx = store.database.begin().await.map_err(internal)?;
    admin
        .record(&mut tx, "firmware.attempt.completed", id)
        .await
        .map_err(|_| internal(sqlx::Error::RowNotFound))?;
    tx.commit().await.map_err(internal)?;
    let attempt = Attempt::load(&store.database, id)
        .await
        .map_err(|_| internal(sqlx::Error::RowNotFound))?;
    Ok((StatusCode::OK, Json(view(&attempt))))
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

async fn stopped(database: &SqlitePool) -> Result<bool, sqlx::Error> {
    sqlx::query_scalar("SELECT stopped_at IS NOT NULL FROM config_stop WHERE singleton=1")
        .fetch_one(database)
        .await
}

impl StageDispatch for Dispatch {
    async fn dispatch_stage(
        &self,
        _attempt: &Attempt,
        artifact: &Path,
    ) -> Result<DispatchReply, StageError> {
        if stopped(&self.database)
            .await
            .map_err(|_| StageError::Dispatch)?
        {
            return Err(StageError::Dispatch);
        }
        let (session, _) = self
            .context
            .connect()
            .await
            .map_err(|_| StageError::Dispatch)?;
        match session.stage(artifact, &self.filename).await {
            Ok(()) => Ok(DispatchReply::Accepted),
            Err(_) => Ok(DispatchReply::LostReply),
        }
    }
    async fn read_staging(&self, attempt: &Attempt) -> Result<StagingState, StageError> {
        let Ok((session, _)) = self.context.connect().await else {
            return Ok(StagingState::Unreadable);
        };
        let Ok(banks) = session.bootbank().await else {
            return Ok(StagingState::Unreadable);
        };
        Ok(
            if banks.active.firmux == attempt.target_version
                || banks.backup.firmux == attempt.target_version
            {
                StagingState::Staged
            } else {
                StagingState::NotStaged
            },
        )
    }
}

impl ActivateDispatch for Dispatch {
    async fn dispatch_activation(&self, attempt: &Attempt) -> Result<DispatchReply, ActivateError> {
        if stopped(&self.database)
            .await
            .map_err(|_| ActivateError::Dispatch)?
        {
            return Err(ActivateError::Held);
        }
        let (session, _) = self
            .context
            .connect()
            .await
            .map_err(|_| ActivateError::Dispatch)?;
        let _ = attempt;
        match session.activate().await {
            Ok(()) => Ok(DispatchReply::Accepted),
            Err(_) => Ok(DispatchReply::LostReply),
        }
    }
    async fn dispatch_reboot(&self, _attempt: &Attempt) -> Result<DispatchReply, ActivateError> {
        if stopped(&self.database)
            .await
            .map_err(|_| ActivateError::Dispatch)?
        {
            return Err(ActivateError::Held);
        }
        let (session, _) = self
            .context
            .connect()
            .await
            .map_err(|_| ActivateError::Dispatch)?;
        match session.reboot().await {
            Ok(()) => Ok(DispatchReply::Accepted),
            Err(_) => Ok(DispatchReply::LostReply),
        }
    }
    async fn read_staging(&self, attempt: &Attempt) -> Result<StagingState, ActivateError> {
        let Ok((session, _)) = self.context.connect().await else {
            return Ok(StagingState::Unreadable);
        };
        let Ok(banks) = session.bootbank().await else {
            return Ok(StagingState::Unreadable);
        };
        Ok(
            if banks.active.firmux == attempt.target_version
                || banks.backup.firmux == attempt.target_version
            {
                StagingState::Staged
            } else {
                StagingState::NotStaged
            },
        )
    }
    async fn wait_reconnect(&self, _attempt: &Attempt) -> Result<(), ActivateError> {
        let deadline = Instant::now() + RECONNECT_TIMEOUT;
        loop {
            if self.context.connect().await.is_ok() {
                return Ok(());
            }
            if Instant::now() >= deadline {
                return Err(ActivateError::Held);
            }
            sleep(Duration::from_secs(2)).await;
        }
    }
    async fn read_running_version_fresh(
        &self,
        _attempt: &Attempt,
    ) -> Result<RunningVersion, ActivateError> {
        match self.context.connect().await {
            Ok((_, identity)) => Ok(RunningVersion::Verified {
                model: identity.model,
                version: identity.firmware,
                observed_at: Timestamp::now(),
            }),
            Err(_) => Ok(RunningVersion::Unreadable),
        }
    }
}
