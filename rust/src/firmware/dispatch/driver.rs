use std::{
    net::{IpAddr, SocketAddr},
    path::{Path, PathBuf},
    sync::atomic::{AtomicBool, Ordering},
};

use axum::{Json, http::StatusCode};
use jiff::Timestamp;
use sha2::{Digest, Sha256};

use crate::read_contract::{ExpectedIdentity, Fingerprint, ReadOutcome, Role};

use super::super::{
    Store,
    attempt::Attempt,
    eligibility::{Approval, Candidate, check_eligibility, has_attempt_driver},
    protocol::Step,
};
use super::{
    Context, DEVICE_TIMEOUT, Device, DeviceSecret, Dispatch, STAGE_TIMEOUT,
    activate::{ActivateDispatch, ActivateError, RunningVersion},
    internal,
    reconnect::{ReconnectPolicy, wait_for_reconnect},
    stage::{DispatchReply, StageDispatch, StageError, StagingState},
    vendor::Protocol,
};

/// Lower write-gate snapshot revalidated immediately before each mutating
/// device write (`stage`, then `activate`). Read-only reconciliation after
/// `activate` has been sent is never gated.
#[derive(Clone)]
pub(super) struct WriteGate {
    pub(super) plan_digest: String,
    pub(super) window_key: String,
    pub(super) rollout_id: Option<i64>,
    pub(super) grant_id: i64,
    pub(super) start_utc_ms: Option<i64>,
    pub(super) cutoff_utc_ms: Option<i64>,
}

#[derive(Clone, Copy)]
pub(super) enum WritePhase {
    Start,
    Continue,
}

pub(crate) fn plan_digest(
    device_id: i64,
    sha256: &str,
    model: &str,
    running_version: &str,
    target_version: &str,
) -> String {
    let canonical = format!(
        "firmware_attempt:v1:{device_id}:{sha256}:{model}:{running_version}:{target_version}"
    );
    let digest = Sha256::digest(canonical.as_bytes());
    let mut encoded = String::with_capacity(64);
    for byte in digest {
        use std::fmt::Write as _;
        let _ = write!(encoded, "{byte:02x}");
    }
    encoded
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

pub(super) struct Preflighted {
    pub(super) context: Context,
    pub(super) protocol: Protocol,
    pub(super) fresh: ReadOutcome,
    pub(super) model: String,
    pub(super) firmware: String,
    pub(super) observed_at: Timestamp,
    pub(super) filename: String,
    pub(super) target_version: String,
    pub(super) path: PathBuf,
}

pub(super) async fn device_context(
    store: &Store,
    device_id: i64,
) -> Result<Context, (StatusCode, Json<serde_json::Value>)> {
    let device = sqlx::query_as::<_, Device>("SELECT ip, lower(vendor) AS vendor, model, role, verified_serial, pinned_fingerprint, secret_id, secret_version FROM devices WHERE id=?")
        .bind(device_id).fetch_optional(&store.database).await.map_err(internal)?
        .ok_or_else(|| (StatusCode::NOT_FOUND, Json(serde_json::json!({"detail":"Device not found."}))))?;
    if !has_attempt_driver(&device.vendor) {
        return Err((
            StatusCode::CONFLICT,
            Json(serde_json::json!({"detail":"This vendor has no enabled firmware driver."})),
        ));
    }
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
    Ok(Context {
        address,
        vendor: device.vendor,
        pin,
        expected,
        secret,
        secret_id: device.secret_id,
        secret_version: device.secret_version,
    })
}

pub(in crate::firmware) async fn head_is_eligible(
    store: &Store,
    rollout_id: i64,
    device_id: i64,
    sha256: &str,
    starting_version: &str,
    target_version: &str,
) -> bool {
    if let Err((status, Json(body))) = preflight_device(
        store,
        device_id,
        sha256,
        Some((starting_version, target_version)),
    )
    .await
    {
        let reason = body["detail"]
            .as_str()
            .unwrap_or("Firmware preflight failed.");
        tracing::warn!(
            rollout_id,
            device_id,
            status = status.as_u16(),
            reason,
            "firmware preflight rejected"
        );
        return false;
    }
    true
}

async fn exact_approval(
    database: &sqlx::SqlitePool,
    context: &Context,
    identity: &crate::read_contract::Identity,
    sha256: &str,
) -> Result<(String, i64, String), (StatusCode, Json<serde_json::Value>)> {
    sqlx::query_as::<_, (String, i64, String)>("SELECT a.filename, a.size, p.target_version FROM firmware_artifacts a JOIN firmware_approvals p USING(sha256) WHERE a.sha256=? AND p.vendor=? AND p.model=? AND p.running_version=?")
        .bind(sha256).bind(&context.vendor).bind(&identity.model).bind(&identity.firmware).fetch_optional(database).await.map_err(internal)?
        .ok_or_else(|| (StatusCode::CONFLICT, Json(serde_json::json!({"detail":"No exact firmware approval matches the fresh device identity."}))))
}

pub(super) async fn preflight_device(
    store: &Store,
    device_id: i64,
    sha256: &str,
    frozen_versions: Option<(&str, &str)>,
) -> Result<Preflighted, (StatusCode, Json<serde_json::Value>)> {
    if super::super::leases::blocks_firmware_preflight(&store.database, device_id)
        .await
        .map_err(internal)?
    {
        return Err((
            StatusCode::CONFLICT,
            Json(serde_json::json!({"detail":"Firmware work or recovery blocks this device."})),
        ));
    }
    let context = device_context(store, device_id).await?;
    let (fresh, _) = context.read_vendor(DEVICE_TIMEOUT).await.map_err(|_| {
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
    let (filename, size, target_version) =
        exact_approval(&store.database, &context, identity, sha256).await?;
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
    let protocol = context.protocol(identity, &target_version, sha256, store.dev_firmware_bench)?;
    let approval = Approval {
        vendor: context.vendor.clone(),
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
    let (model, firmware, observed_at) = (
        identity.model.clone(),
        identity.firmware.clone(),
        *observed_at,
    );
    Ok(Preflighted {
        context,
        protocol,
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
    fn vendor(&self) -> &str {
        &self.context.vendor
    }

    async fn dispatch_stage(
        &self,
        attempt: &Attempt,
        artifact: &Path,
    ) -> Result<DispatchReply, StageError> {
        if !matches!(self.protocol, Protocol::Tachyon) {
            let sent = AtomicBool::new(false);
            return match self
                .native_step(
                    attempt,
                    Step::Upload {
                        artifact,
                        filename: &self.filename,
                    },
                    WritePhase::Start,
                    &sent,
                )
                .await
            {
                Ok(_) => Ok(DispatchReply::Accepted),
                Err(_) if sent.load(Ordering::Relaxed) => Ok(DispatchReply::LostReply),
                Err(_) => Err(StageError::Dispatch),
            };
        }
        let (session, _) = self
            .context
            .connect_with_timeout(STAGE_TIMEOUT)
            .await
            .map_err(|_| StageError::Dispatch)?;
        let phase = if self.stage_started.load(Ordering::Relaxed) {
            WritePhase::Continue
        } else {
            WritePhase::Start
        };
        if !write_gate_allows(
            &self.database,
            &self.gate,
            Timestamp::now().as_millisecond(),
            phase,
        )
        .await
        {
            return Err(StageError::Dispatch);
        }
        self.stage_started.store(true, Ordering::Relaxed);
        match session.stage(artifact, &self.filename).await {
            Ok(()) => Ok(DispatchReply::Accepted),
            Err(_) => Ok(DispatchReply::LostReply),
        }
    }
    async fn read_staging(&self, attempt: &Attempt) -> Result<StagingState, StageError> {
        Ok(self.read_staging_state(&attempt.target_version).await)
    }
}

impl ActivateDispatch for Dispatch {
    async fn dispatch_activation(&self, attempt: &Attempt) -> Result<DispatchReply, ActivateError> {
        if !matches!(self.protocol, Protocol::Tachyon) {
            let sent = AtomicBool::new(false);
            return match self
                .native_step(attempt, Step::Activate, WritePhase::Continue, &sent)
                .await
            {
                Ok(_) => Ok(DispatchReply::Accepted),
                Err(_) if sent.load(Ordering::Relaxed) => Ok(DispatchReply::LostReply),
                Err(_) => Err(ActivateError::Held),
            };
        }
        let (session, _) = self
            .context
            .connect()
            .await
            .map_err(|_| ActivateError::Dispatch)?;
        // Last check before the mutating activate write is sent. Once
        // activate has been sent, read-only reconciliation below (reboot
        // verification, reconnect, fresh version read) is not gated.
        if !write_gate_allows(
            &self.database,
            &self.gate,
            Timestamp::now().as_millisecond(),
            WritePhase::Continue,
        )
        .await
        {
            return Err(ActivateError::Held);
        }
        *self
            .pre_update_uptime
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = session.uptime;
        match session.activate().await {
            Ok(()) => Ok(DispatchReply::Accepted),
            Err(_) => Ok(DispatchReply::LostReply),
        }
    }
    async fn dispatch_reboot(&self, attempt: &Attempt) -> Result<DispatchReply, ActivateError> {
        if matches!(self.protocol, Protocol::Tachyon) {
            return Ok(DispatchReply::Accepted);
        }
        let sent = AtomicBool::new(false);
        match self
            .native_step(attempt, Step::Reboot, WritePhase::Continue, &sent)
            .await
        {
            Ok(_) => Ok(DispatchReply::Accepted),
            Err(_) if sent.load(Ordering::Relaxed) => Ok(DispatchReply::Accepted),
            Err(_) => Err(ActivateError::Held),
        }
    }

    async fn read_staging(&self, attempt: &Attempt) -> Result<StagingState, ActivateError> {
        Ok(self.read_staging_state(&attempt.target_version).await)
    }
    async fn wait_reconnect(&self, attempt: &Attempt) -> Result<(), ActivateError> {
        let policy = ReconnectPolicy::for_vendor(
            &self.context.vendor,
            &attempt.starting_version,
            self.context.address.ip().is_loopback(),
        );
        let baseline = *self
            .pre_update_uptime
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        wait_for_reconnect(self.context.address, policy, baseline, || async {
            if matches!(self.protocol, Protocol::Tachyon) {
                self.connect_after_flash(attempt)
                    .await
                    .map(|(session, _, _)| super::reconnect::Observation::Uptime(session.uptime))
            } else {
                self.context
                    .read_vendor_identity()
                    .await
                    .map(|identity| {
                        super::reconnect::Observation::TargetRunning(
                            super::super::protocol::version::matches(
                                &self.context.vendor,
                                &attempt.target_version,
                                &identity.firmware,
                            ),
                        )
                    })
                    .map_err(|error| match error {
                        crate::read_contract::ReadError::CertificateChanged => {
                            crate::read_contract::ReadError::IdentityMismatch
                        }
                        error => error,
                    })
            }
        })
        .await
        .map_err(|()| ActivateError::Held)?;
        self.record_reboot_proof();
        Ok(())
    }
    async fn read_running_version_fresh(
        &self,
        attempt: &Attempt,
    ) -> Result<RunningVersion, ActivateError> {
        let identity = if !matches!(self.protocol, Protocol::Tachyon) {
            if attempt.state == super::super::attempt::State::Verifying {
                self.native_step(
                    attempt,
                    Step::Verify,
                    WritePhase::Continue,
                    &AtomicBool::new(false),
                )
                .await
            } else {
                self.context.read_vendor_identity().await
            }
        } else if attempt.state == super::super::attempt::State::Verifying {
            self.verify_after_flash(attempt).await
        } else {
            self.context.connect().await.map(|(_, identity)| identity)
        };
        match identity {
            Ok(mut identity) => {
                if !matches!(self.protocol, Protocol::Tachyon)
                    && super::super::protocol::version::matches(
                        &self.context.vendor,
                        &attempt.target_version,
                        &identity.firmware,
                    )
                {
                    identity.firmware.clone_from(&attempt.target_version);
                }
                Ok(RunningVersion::Verified {
                    model: identity.model,
                    version: identity.firmware,
                    observed_at: Timestamp::now(),
                })
            }
            Err(_) => Ok(RunningVersion::Unreadable),
        }
    }
}

#[cfg(test)]
pub(super) mod gate_tests {
    use super::WriteGate;
    use super::{WritePhase, write_gate_allows};
    use sqlx::SqlitePool;

    pub(in crate::firmware::dispatch) async fn fixture() -> (SqlitePool, WriteGate, i64) {
        let pool = SqlitePool::connect("sqlite::memory:").await.unwrap();
        crate::bootstrap::storage::MIGRATIONS
            .run(&pool)
            .await
            .unwrap();
        let user_id: i64 = sqlx::query_scalar(
            "INSERT INTO users (username, password_hash, role) VALUES ('boss', '', 'admin') RETURNING id",
        )
        .fetch_one(&pool)
        .await
        .unwrap();
        let key_id: i64 = sqlx::query_scalar(
            "INSERT INTO hardware_keys (user_id, credential_id, public_key_sec1, label) VALUES (?, ?, ?, 'k') RETURNING id",
        )
        .bind(user_id)
        .bind(vec![3u8; 16])
        .bind(vec![4u8; 65])
        .fetch_one(&pool)
        .await
        .unwrap();
        let digest = "cd".repeat(32);
        let grant_id: i64 = sqlx::query_scalar(
            "INSERT INTO armed_grants (plan_digest, window_key, key_id, user_id, sign_count, armed_at, expires_at, consumed_at) VALUES (?, 'sched:w', ?, ?, 1, unixepoch(), unixepoch() + 7200, unixepoch()) RETURNING id",
        )
        .bind(&digest)
        .bind(key_id)
        .bind(user_id)
        .fetch_one(&pool)
        .await
        .unwrap();
        sqlx::query("INSERT INTO armed_grant_dispatch_bindings (grant_id, job_kind, job_id) VALUES (?, 'firmware_rollout', 7)")
            .bind(grant_id)
            .execute(&pool)
            .await
            .unwrap();
        sqlx::query(
            "INSERT INTO firmware_rollouts (id, status, window_key, cutoff_utc_ms, ramp_ordinal, job_id, plan_digest, scheduled, start_utc_ms) \
             VALUES (7, 'running', 'sched:w', 12700, 1, 'fw-1', ?, 1, 10000)",
        )
        .bind(&digest)
        .execute(&pool)
        .await
        .unwrap();
        let gate = WriteGate {
            plan_digest: digest,
            window_key: "sched:w".into(),
            rollout_id: Some(7),
            grant_id,
            start_utc_ms: Some(10_000),
            cutoff_utc_ms: Some(12_700),
        };
        (pool, gate, user_id)
    }

    #[tokio::test]
    async fn gate_enforces_start_cutoff_demotion_revocation_and_stop() {
        let (pool, gate, user_id) = fixture().await;
        // 02:59 CT equivalent: before start refuses; exact start allows.
        assert!(!write_gate_allows(&pool, &gate, 9_999, WritePhase::Start).await);
        assert!(write_gate_allows(&pool, &gate, 10_000, WritePhase::Start).await);
        // Effective cutoff (03:45 CT with the 15-minute reserve): refuses.
        assert!(write_gate_allows(&pool, &gate, 12_699, WritePhase::Start).await);
        assert!(!write_gate_allows(&pool, &gate, 12_700, WritePhase::Start).await);
        // Demotion between stage and activate blocks the next write.
        sqlx::query("UPDATE users SET role='viewer' WHERE id=?")
            .bind(user_id)
            .execute(&pool)
            .await
            .unwrap();
        assert!(!write_gate_allows(&pool, &gate, 10_500, WritePhase::Start).await);
        sqlx::query("UPDATE users SET role='admin' WHERE id=?")
            .bind(user_id)
            .execute(&pool)
            .await
            .unwrap();
        assert!(write_gate_allows(&pool, &gate, 10_500, WritePhase::Start).await);
        // Revocation blocks.
        sqlx::query("UPDATE armed_grants SET revoked_at=unixepoch() WHERE id=?")
            .bind(gate.grant_id)
            .execute(&pool)
            .await
            .unwrap();
        assert!(!write_gate_allows(&pool, &gate, 10_500, WritePhase::Start).await);
        // Global Stop blocks even an otherwise valid gate.
        sqlx::query("UPDATE armed_grants SET revoked_at=NULL WHERE id=?")
            .bind(gate.grant_id)
            .execute(&pool)
            .await
            .unwrap();
        sqlx::query(
            "UPDATE config_stop SET actor='boss', reason='halt', stopped_at=unixepoch() WHERE singleton=1",
        )
            .execute(&pool)
            .await
            .unwrap();
        assert!(!write_gate_allows(&pool, &gate, 10_500, WritePhase::Start).await);
    }

    #[tokio::test]
    async fn started_flash_can_finish_after_cutoff_and_grant_expiry() {
        let (pool, gate, _) = fixture().await;
        assert!(write_gate_allows(&pool, &gate, 12_699, WritePhase::Start).await);
        sqlx::query("UPDATE armed_grants SET armed_at=1, expires_at=2")
            .execute(&pool)
            .await
            .unwrap();

        assert!(!write_gate_allows(&pool, &gate, 12_700, WritePhase::Start).await);
        assert!(write_gate_allows(&pool, &gate, 12_700, WritePhase::Continue).await);
        sqlx::query("UPDATE armed_grants SET revoked_at=unixepoch()")
            .execute(&pool)
            .await
            .unwrap();
        assert!(!write_gate_allows(&pool, &gate, 12_700, WritePhase::Continue).await);
    }

    #[tokio::test]
    async fn cancelling_or_holding_rollout_blocks_gate_even_with_active_grant() {
        let (pool, gate, _user_id) = fixture().await;
        assert!(write_gate_allows(&pool, &gate, 10_500, WritePhase::Start).await);
        for status in ["cancelled", "held"] {
            sqlx::query("UPDATE firmware_rollouts SET status=? WHERE id=7")
                .bind(status)
                .execute(&pool)
                .await
                .unwrap();
            assert!(
                !write_gate_allows(&pool, &gate, 10_500, WritePhase::Start).await,
                "rollout status {status} must block the gate"
            );
        }
        sqlx::query("UPDATE firmware_rollouts SET status='running' WHERE id=7")
            .execute(&pool)
            .await
            .unwrap();
        assert!(write_gate_allows(&pool, &gate, 10_500, WritePhase::Start).await);
    }
}
