use base64::{Engine, engine::general_purpose::URL_SAFE};
use fernet::Fernet;
use serde_json::{Map, Value};
use sha2::{Digest, Sha256};
use sqlx::{Sqlite, Transaction};
use tokio::time::{Instant, timeout_at};
use zeroize::Zeroizing;

use crate::{
    read_contract::{Credential, ReadError, Role, Target},
    recovery::SecretStore,
    tachyon::{prepare_ntp, read_ntp_document},
};

use super::{AttemptOutcome, ClaimAudit, ClockReading, DispatchFence, Lease, Queue, QueueError};

pub(super) struct PrePush<'a> {
    pub(super) target: &'a Target<'a>,
    pub(super) firmware: &'a str,
    pub(super) server: &'a str,
    pub(super) before: &'a Value,
    pub(super) desired: &'a Value,
}

pub(super) struct PostPush<'a> {
    pub(super) store: &'a SecretStore,
    pub(super) target: &'a Target<'a>,
    pub(super) firmware: &'a str,
    pub(super) document: Value,
}

impl<A: ClaimAudit> Queue<A> {
    /// Apply the approved NTP server and verify the complete Tachyon document.
    /// A failed or mismatched readback leaves the attempt reserved for recovery.
    ///
    /// ```compile_fail,E0603
    /// use sixtyops_manager::tachyon::prepare_ntp;
    /// ```
    ///
    /// # Errors
    ///
    /// Returns a safe read, permit or storage error. An uncertain result must be
    /// reconciled through a fresh read, without a repeat write.
    #[expect(
        clippy::too_many_arguments,
        reason = "Keep the lease, approved change and pinned device inputs explicit"
    )]
    pub async fn execute_tachyon_ntp(
        &self,
        store: &SecretStore,
        lease: &Lease,
        target_id: i64,
        fence: &DispatchFence<'_>,
        target: &Target<'_>,
        credential: &Credential<'_>,
        firmware: &str,
        server: &str,
        clock: impl Fn() -> ClockReading,
    ) -> Result<bool, QueueError> {
        self.execute_tachyon_ntp_checked(
            store,
            lease,
            target_id,
            fence,
            target,
            credential,
            firmware,
            server,
            clock,
            |_, _| {},
            |_, _| true,
        )
        .await
    }

    #[expect(
        clippy::too_many_arguments,
        reason = "The bench adds a reservation and document check to normal dispatch"
    )]
    pub(crate) async fn execute_tachyon_ntp_checked(
        &self,
        store: &SecretStore,
        lease: &Lease,
        target_id: i64,
        fence: &DispatchFence<'_>,
        target: &Target<'_>,
        credential: &Credential<'_>,
        firmware: &str,
        server: &str,
        clock: impl Fn() -> ClockReading,
        on_operation: impl Fn(&'static str, Option<ReadError>),
        check: impl Fn(&Value, &Value) -> bool,
    ) -> Result<bool, QueueError> {
        on_operation("prepare NTP write", None);
        let deadline = target
            .deadline
            .min(Instant::now() + lease.remaining_budget(clock().monotonic));
        let prepared = timeout_at(
            deadline,
            prepare_ntp(target_id, target, credential, firmware, server),
        )
        .await
        .unwrap_or(Err(ReadError::Deadline))
        .map_err(|error| {
            on_operation("prepare NTP write", Some(error));
            QueueError::TransitionRejected
        })?;
        if !check(&prepared.before, &prepared.desired) {
            on_operation("hold after failed preflight", None);
            self.hold_before_dispatch(lease, &clock).await?;
            on_operation("check bench preflight", None);
            return Ok(false);
        }
        let pre = PrePush {
            target,
            firmware,
            server,
            before: &prepared.before,
            desired: &prepared.desired,
        };
        on_operation("grant write permit", None);
        let permit = self
            .grant_with_capture(store, lease, target_id, fence, &clock, Some(&pre))
            .await?;
        let attempt = (target_id, permit.attempt_id());
        if prepared.before != prepared.desired {
            // Some firmware can apply the dry-run POST. Reserve the attempt
            // before that request and check its effect before sending again.
            on_operation("dry run", None);
            if Instant::now() >= deadline {
                on_operation("dry run", Some(ReadError::Deadline));
                return Ok(false);
            }
            let validation = timeout_at(deadline, prepared.validate()).await;
            on_operation("verify dry run readback", None);
            let current =
                match timeout_at(deadline, read_ntp_document(target, credential, firmware))
                    .await
                    .unwrap_or(Err(ReadError::Deadline))
                {
                    Ok(current) => current,
                    Err(error) => {
                        on_operation("verify dry run readback", Some(error));
                        return Ok(false);
                    }
                };
            if current == prepared.desired {
                on_operation("record config applied during dry run", None);
                let post = PostPush {
                    store,
                    target,
                    firmware,
                    document: current,
                };
                return self
                    .record_with_capture(
                        lease,
                        attempt,
                        AttemptOutcome::Succeeded,
                        clock,
                        Some(post),
                    )
                    .await;
            }
            if !matches!(validation, Ok(true)) {
                on_operation("dry run", validation.err().map(|_| ReadError::Deadline));
                return Ok(false);
            }
            if current != prepared.before {
                return Ok(false);
            }
            on_operation("recheck write permit", None);
            if !self
                .can_apply_after_dry_run(store, lease, &permit, &pre, &clock)
                .await?
                || !check(&prepared.before, &prepared.desired)
                || Instant::now() >= deadline
            {
                return Ok(false);
            }
            on_operation("send NTP write", None);
            let _ = timeout_at(deadline, prepared.send(permit)).await;
        }
        on_operation("verify write readback", None);
        self.read_tachyon_outcome(store, lease, attempt, target, credential, firmware, clock)
            .await
    }

    /// Verify an outstanding Tachyon attempt without sending a write.
    ///
    /// # Errors
    ///
    /// Returns an error for a stale lease or unavailable result storage.
    pub async fn recover_tachyon_ntp(
        &self,
        store: &SecretStore,
        lease: &Lease,
        target: &Target<'_>,
        credential: &Credential<'_>,
        firmware: &str,
        clock: impl Fn() -> ClockReading,
    ) -> Result<bool, QueueError> {
        let mut conn = self.pool.acquire().await?;
        let attempt = Self::pending_attempt(&mut conn, lease).await?;
        drop(conn);
        self.read_tachyon_outcome(store, lease, attempt, target, credential, firmware, clock)
            .await
    }

    #[expect(
        clippy::too_many_arguments,
        reason = "Dispatch and recovery supply the same pinned read inputs"
    )]
    async fn read_tachyon_outcome(
        &self,
        store: &SecretStore,
        lease: &Lease,
        attempt: (i64, i64),
        target: &Target<'_>,
        credential: &Credential<'_>,
        firmware: &str,
        clock: impl Fn() -> ClockReading,
    ) -> Result<bool, QueueError> {
        let budget = lease.remaining_budget(clock().monotonic);
        if budget.is_zero() {
            return Ok(false);
        }
        let Ok(Ok(document)) = timeout_at(
            target.deadline.min(Instant::now() + budget),
            read_ntp_document(target, credential, firmware),
        )
        .await
        else {
            return Ok(false);
        };
        let post = PostPush {
            store,
            target,
            firmware,
            document,
        };
        self.record_with_capture(lease, attempt, AttemptOutcome::Succeeded, clock, Some(post))
            .await
    }
}

pub(super) async fn matches_inventory(
    tx: &mut Transaction<'_, Sqlite>,
    id: i64,
    target: &Target<'_>,
    firmware: &str,
) -> Result<bool, QueueError> {
    let role = match target.expected.role {
        Role::Ap => "ap",
        Role::Cpe => "cpe",
    };
    if !crate::tachyon::ntp_port_allowed(target.address) {
        return Ok(false);
    }
    Ok(sqlx::query_scalar(
        "SELECT EXISTS(SELECT 1 FROM devices WHERE id = ? AND ip = ? AND vendor = 'tachyon' COLLATE NOCASE
         AND model = ? COLLATE NOCASE AND role = ? AND verified_serial = ?
         AND firmware_version = ? AND pinned_fingerprint = ?)",
    )
    .bind(id)
    .bind(target.address.ip().to_canonical().to_string())
    .bind(&target.expected.model)
    .bind(role)
    .bind(&target.expected.verified_serial)
    .bind(firmware)
    .bind(target.approved_pin.as_ref().map(<[u8; 32]>::as_slice))
    .fetch_one(&mut **tx)
    .await?)
}

pub(super) async fn proof(
    store: &SecretStore,
    tx: &mut Transaction<'_, Sqlite>,
    target: &Target<'_>,
    firmware: &str,
    document: &Value,
) -> Result<(Fernet, [u8; 32]), QueueError> {
    let (_, _, key) = store
        .snapshot_keys(tx)
        .await
        .map_err(|_| QueueError::TransitionRejected)?;
    let keyed = Sha256::new()
        .chain_update(b"manager.ntp-readback.v1:")
        .chain_update(key.as_ref())
        .finalize();
    let key = Zeroizing::new(URL_SAFE.encode(keyed));
    let cipher = Fernet::new(&key).ok_or(QueueError::TransitionRejected)?;
    let frame = Zeroizing::new(
        serde_json::to_vec(&(
            target.address,
            target.approved_pin,
            &target.expected.model,
            target.expected.role,
            &target.expected.verified_serial,
            firmware,
            document,
        ))
        .map_err(|_| QueueError::TransitionRejected)?,
    );
    Ok((cipher, Sha256::digest(frame.as_slice()).into()))
}

pub(super) async fn snapshot(
    store: &SecretStore,
    tx: &mut Transaction<'_, Sqlite>,
    target: i64,
    time: i64,
    export: Map<String, Value>,
) -> Result<i64, QueueError> {
    store
        .save_config_snapshot(tx, target, time, export)
        .await
        .map(|saved| saved.id)
        .map_err(|_| QueueError::TransitionRejected)
}
