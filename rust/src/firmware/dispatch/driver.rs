use std::{
    net::{IpAddr, SocketAddr},
    path::{Path, PathBuf},
};

use axum::{Json, http::StatusCode};
use jiff::Timestamp;
use tokio::time::Instant;

use crate::read_contract::{ExpectedIdentity, Fingerprint, ReadOutcome, Role, Target};

use super::super::{
    Store,
    attempt::Attempt,
    eligibility::{Approval, Candidate, check_eligibility},
};
use super::{
    Context, DEVICE_TIMEOUT, Device, DeviceSecret, Dispatch,
    activate::{ActivateDispatch, ActivateError, RunningVersion},
    internal,
    reconnect::{ReconnectPolicy, wait_for_reconnect},
    stage::{DispatchReply, StageDispatch, StageError, StagingState},
    stopped,
};

pub(super) struct Preflighted {
    pub(super) context: Context,
    pub(super) fresh: ReadOutcome,
    pub(super) model: String,
    pub(super) firmware: String,
    pub(super) observed_at: Timestamp,
    pub(super) filename: String,
    pub(super) target_version: String,
    pub(super) path: PathBuf,
}

#[expect(
    clippy::too_many_lines,
    reason = "Keep pinned identity, live poll, approval, and artifact checks in one reviewable flow"
)]
pub(super) async fn preflight_device(
    store: &Store,
    device_id: i64,
    sha256: &str,
    frozen_versions: Option<(&str, &str)>,
) -> Result<Preflighted, (StatusCode, Json<serde_json::Value>)> {
    let device = sqlx::query_as::<_, Device>("SELECT ip, model, role, verified_serial, pinned_fingerprint, secret_id, secret_version FROM devices WHERE id=? AND vendor='tachyon' COLLATE NOCASE")
        .bind(device_id).fetch_optional(&store.database).await.map_err(internal)?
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
        .bind(sha256).bind(&identity.model).bind(&identity.firmware).fetch_optional(&store.database).await.map_err(internal)?
        .ok_or_else(|| (StatusCode::CONFLICT, Json(serde_json::json!({"detail":"No exact firmware approval matches the fresh device identity."}))))?;
    if frozen_versions
        .is_some_and(|(starting, target)| starting != identity.firmware || target != target_version)
    {
        return Err((
            StatusCode::CONFLICT,
            Json(
                serde_json::json!({"detail":"Fresh device firmware does not match the frozen rollout approval."}),
            ),
        ));
    }
    let approval = Approval {
        vendor: "tachyon".into(),
        model: identity.model.clone(),
        sha256: sha256.to_owned(),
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
    let path = store.directory.join(sha256);
    if !store
        .intact(sha256, size)
        .await
        .map_err(|_| internal(sqlx::Error::RowNotFound))?
    {
        return Err((
            StatusCode::CONFLICT,
            Json(serde_json::json!({"detail":"Approved image is unavailable."})),
        ));
    }
    let model = identity.model.clone();
    let firmware = identity.firmware.clone();
    let observed_at = *observed_at;
    Ok(Preflighted {
        context,
        fresh,
        model,
        firmware,
        observed_at,
        filename,
        target_version,
        path,
    })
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
    async fn wait_reconnect(&self, attempt: &Attempt) -> Result<(), ActivateError> {
        let policy = ReconnectPolicy::for_firmware(
            &attempt.starting_version,
            self.context.address.ip().is_loopback(),
        );
        wait_for_reconnect(self.context.address, policy, || async {
            self.context.connect().await.is_ok()
        })
        .await
        .map_err(|()| ActivateError::Held)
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
