use std::collections::BTreeMap;
use std::time::Duration;

use crate::config_restore::apply::{
    ApplyHold, ApplyOutcome, ApplyUnknown, SendError, is_safe_field,
};
use crate::config_restore::{RestoreOutcome, RestoreView, build_restore_patch};

use base64::{Engine, engine::general_purpose::URL_SAFE};
use fernet::Fernet;
use serde_json::{Map, Value};
use sha2::{Digest, Sha256};
use sqlx::{Sqlite, Transaction};
use tokio::time::{Instant, sleep_until, timeout_at};
use zeroize::Zeroizing;

use crate::{
    queue::Transition,
    read_contract::{Credential, ReadError, Role, Target},
    recovery::SecretStore,
    tachyon::{prepare_ntp, read_ntp_document},
};

#[path = "release.rs"]
mod release;

use super::{
    Capture, ClaimAudit, ClockReading, DispatchFence, DispatchPermit, Lease, Queue, QueueError,
    ResultEvidence,
};

pub(super) struct PrePush<'a> {
    pub(super) target: &'a Target<'a>,
    pub(super) firmware: &'a str,
    pub(super) server: &'a str,
    pub(super) before: &'a Value,
    pub(super) desired: &'a Value,
}

/// Closed until bench evidence proves the Tachyon partial-apply write.
/// A later bench-backed change flips this; nothing may reuse the NTP
/// full-document send in the meantime.
pub(super) const RESTORE_DISPATCH_OPEN: bool = false;

const RESTORE_MAGIC: &[u8] = b"manager-restore-v1:";

pub(super) struct RestorePre<'a> {
    pub(super) target: &'a Target<'a>,
    pub(super) firmware: &'a str,
    pub(super) patch: &'a BTreeMap<String, Value>,
    pub(super) before: &'a Value,
}

pub(super) struct RestorePost<'a> {
    pub(super) store: &'a SecretStore,
    pub(super) target: &'a Target<'a>,
    pub(super) firmware: &'a str,
    pub(super) document: Value,
    pub(super) patch: &'a BTreeMap<String, Value>,
}

pub(super) struct PostPush<'a> {
    pub(super) store: &'a SecretStore,
    pub(super) target: &'a Target<'a>,
    pub(super) firmware: &'a str,
    pub(super) document: Value,
}

const WRITE_PENDING: u8 = 0;
const NO_WRITE: u8 = 1;

impl<A: ClaimAudit> Queue<A> {
    /// Apply the approved NTP server and verify the complete Tachyon document.
    /// A failed dry run or unconfirmed readback keeps the AP reserved for recovery.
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
    #[expect(
        clippy::too_many_lines,
        reason = "Keep permit, dry-run verification and dispatch in execution order"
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
        let preflight = Target {
            deadline: request_deadline(target, lease, clock()),
            ..*target
        };
        let prepared = timeout_at(
            preflight.deadline,
            prepare_ntp(target_id, &preflight, credential, firmware, server),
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
            .grant_with_capture(
                store,
                lease,
                target_id,
                fence,
                &clock,
                Some(Capture::Ntp(&pre)),
            )
            .await?;
        let attempt = (target_id, permit.attempt_id());
        if prepared.before != prepared.desired {
            // Some firmware can apply the dry-run POST. Reserve the attempt
            // before that request and check its effect before sending again.
            on_operation("dry run", None);
            let deadline = request_deadline(target, lease, clock());
            if Instant::now() >= deadline {
                on_operation("dry run", Some(ReadError::Deadline));
                return Ok(false);
            }
            let validation = timeout_at(deadline, prepared.validate())
                .await
                .unwrap_or(Err(ReadError::Deadline));
            on_operation("verify dry run readback", None);
            let current = match read_after_write(target, lease, &clock, credential, firmware).await
            {
                Ok(current) => current,
                Err(error) => {
                    on_operation("verify dry run readback", Some(error));
                    self.release_for_tachyon_recovery(lease, &clock).await?;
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
                    .record_result(lease, attempt, ResultEvidence::Tachyon(post), clock)
                    .await;
            }
            if let Err(error) = validation {
                on_operation("dry run", Some(error));
                self.release_for_tachyon_recovery(lease, &clock).await?;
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
            {
                return Ok(false);
            }
            on_operation("send NTP write", None);
            let deadline = request_deadline(target, lease, clock());
            if Instant::now() >= deadline {
                on_operation("send NTP write", Some(ReadError::Deadline));
                return Ok(false);
            }
            let _ = timeout_at(deadline, prepared.send(permit)).await;
        }
        on_operation("verify write readback", None);
        let document = match read_after_write(target, lease, &clock, credential, firmware).await {
            Ok(document) => document,
            Err(error) => {
                on_operation("verify write readback", Some(error));
                self.release_for_tachyon_recovery(lease, clock).await?;
                return Ok(false);
            }
        };
        let post = PostPush {
            store,
            target,
            firmware,
            document,
        };
        self.record_result(lease, attempt, ResultEvidence::Tachyon(post), clock)
            .await
    }

    /// Resolve an outstanding Tachyon attempt by reading the full document.
    /// Returns true when readback matches the desired document.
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
        let budget = lease.remaining_budget(clock().monotonic);
        if budget.is_zero() {
            return Ok(false);
        }
        let target = Target {
            deadline: target.deadline.min(Instant::now() + budget),
            ..*target
        };
        let Ok(document) = read_with_deadline(&target, credential, firmware).await else {
            return Ok(false);
        };
        let post = PostPush {
            store,
            target: &target,
            firmware,
            document,
        };
        let resolved = self
            .record_result(lease, attempt, ResultEvidence::Tachyon(post), &clock)
            .await?;
        if !resolved {
            self.release_for_tachyon_recovery(lease, clock).await?;
        }
        Ok(resolved)
    }

    /// Restore one approved Safe patch through the B5c executor, reusing
    /// the pinned Tachyon session. Re-reads and rebuilds under the lease
    /// first; any drift holds with zero writes. Real dispatch is closed
    /// (`RESTORE_DISPATCH_OPEN`) until bench evidence proves partial apply.
    ///
    /// # Errors
    ///
    /// Returns a storage or permit error. Uncertain effects stay
    /// outstanding for recovery and are never resent from here.
    #[expect(
        clippy::too_many_arguments,
        reason = "Keep lease, fence, pinned target and approved patch explicit"
    )]
    pub async fn execute_tachyon_restore(
        &self,
        store: &SecretStore,
        lease: &Lease,
        target_id: i64,
        fence: &DispatchFence<'_>,
        target: &Target<'_>,
        credential: &Credential<'_>,
        firmware: &str,
        identity: &crate::config_restore::DeviceIdentity,
        snapshot: &RestoreView,
        approved_fields: &[&str],
        approved_patch: &BTreeMap<String, Value>,
        clock: impl Fn() -> ClockReading,
    ) -> Result<ApplyOutcome, QueueError> {
        let preflight = Target {
            deadline: request_deadline(target, lease, clock()),
            ..*target
        };
        let document = match read_with_deadline(&preflight, credential, firmware).await {
            Ok(document) => document,
            Err(error) => {
                return Ok(ApplyOutcome::Held(ApplyHold::LiveReadFailed(format!(
                    "{error:?}"
                ))));
            }
        };
        let live = RestoreView::new(identity.clone(), document.clone());
        let rebuilt = match build_restore_patch(&live, snapshot, approved_fields) {
            RestoreOutcome::Patch(patch) => patch,
            RestoreOutcome::NoOp => {
                return Ok(if approved_patch.is_empty() {
                    ApplyOutcome::NoOp
                } else {
                    ApplyOutcome::Held(ApplyHold::PatchChanged)
                });
            }
            RestoreOutcome::Hold(reason) => {
                return Ok(ApplyOutcome::Held(ApplyHold::RebuildHeld(reason)));
            }
        };
        if &rebuilt != approved_patch {
            return Ok(ApplyOutcome::Held(ApplyHold::PatchChanged));
        }
        for field in approved_patch.keys() {
            if !is_safe_field(field) {
                return Ok(ApplyOutcome::Held(ApplyHold::NonSafeField(field.clone())));
            }
        }
        let pre = RestorePre {
            target,
            firmware,
            patch: approved_patch,
            before: &document,
        };
        let mut permit = self
            .grant_with_capture(
                store,
                lease,
                target_id,
                fence,
                &clock,
                Some(Capture::Restore(&pre)),
            )
            .await?;
        let digest = restore_patch_digest(target, firmware, approved_patch)?;
        let sent = dispatch_restore_once(&mut permit, digest, approved_patch, |_| {
            Err(SendError::Failed("partial apply unproven".into()))
        });
        match sent {
            ApplyOutcome::Held(hold) => return Ok(ApplyOutcome::Held(hold)),
            ApplyOutcome::Unknown(unknown) => {
                self.release_for_tachyon_recovery(lease, &clock).await?;
                return Ok(ApplyOutcome::Unknown(unknown));
            }
            ApplyOutcome::NoOp => return Ok(ApplyOutcome::NoOp),
            ApplyOutcome::Applied { .. } => {}
        }
        let document = match read_after_write(target, lease, &clock, credential, firmware).await {
            Ok(document) => document,
            Err(error) => {
                self.release_for_tachyon_recovery(lease, &clock).await?;
                return Ok(ApplyOutcome::Unknown(ApplyUnknown::ReadBackFailed(
                    format!("{error:?}"),
                )));
            }
        };
        let bad = approved_patch
            .iter()
            .find(|(path, value)| document.pointer(path) != Some(*value))
            .map_or_default(|(path, _)| path.clone());
        let post = RestorePost {
            store,
            target,
            firmware,
            document: document.clone(),
            patch: approved_patch,
        };
        let resolved = self
            .record_result(
                lease,
                (target_id, permit.attempt_id()),
                ResultEvidence::Restore(post),
                &clock,
            )
            .await?;
        if resolved {
            return Ok(ApplyOutcome::Applied {
                fields: approved_patch.len(),
            });
        }
        self.release_for_tachyon_recovery(lease, &clock).await?;
        Ok(ApplyOutcome::Unknown(ApplyUnknown::ReadBackMismatch(bad)))
    }

    async fn release_for_tachyon_recovery(
        &self,
        lease: &Lease,
        clock: impl Fn() -> ClockReading,
    ) -> Result<(), QueueError> {
        if !lease.remaining_budget(clock().monotonic).is_zero() {
            self.transition(lease, clock, Transition::RequireRecovery)
                .await?;
        }
        Ok(())
    }
}

const REQUEST_BUDGET: Duration = Duration::from_secs(10);
const READBACK_BUDGET: Duration = Duration::from_secs(8);
const READBACK_RETRY_DELAY: Duration = Duration::from_secs(2);
const READBACK_ATTEMPTS: usize = 3;

fn request_deadline(target: &Target<'_>, lease: &Lease, clock: ClockReading) -> Instant {
    target
        .deadline
        .min(Instant::now() + REQUEST_BUDGET.min(lease.remaining_budget(clock.monotonic)))
}

async fn read_after_write(
    target: &Target<'_>,
    lease: &Lease,
    clock: impl Fn() -> ClockReading,
    credential: &Credential<'_>,
    firmware: &str,
) -> Result<Value, ReadError> {
    let end = target
        .deadline
        .min(Instant::now() + lease.remaining_budget(clock().monotonic));
    let mut retry_delays = [READBACK_RETRY_DELAY; READBACK_ATTEMPTS - 1].into_iter();
    loop {
        let attempt = Target {
            deadline: end.min(Instant::now() + READBACK_BUDGET),
            ..*target
        };
        let result = read_with_deadline(&attempt, credential, firmware).await;
        // Tachyon can return HTTP 503 as InvalidResponse while the AP reloads.
        if !matches!(
            result,
            Err(ReadError::Deadline | ReadError::Transport | ReadError::InvalidResponse)
        ) {
            return result;
        }
        let Some(delay) = retry_delays.next() else {
            return result;
        };
        let retry_at = Instant::now() + delay;
        if retry_at >= end {
            return result;
        }
        sleep_until(retry_at).await;
    }
}

async fn read_with_deadline(
    target: &Target<'_>,
    credential: &Credential<'_>,
    firmware: &str,
) -> Result<Value, ReadError> {
    if Instant::now() >= target.deadline {
        return Err(ReadError::Deadline);
    }
    timeout_at(
        target.deadline,
        read_ntp_document(target, credential, firmware),
    )
    .await
    .unwrap_or(Err(ReadError::Deadline))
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

pub(super) async fn capture_proof(
    store: &SecretStore,
    tx: &mut Transaction<'_, Sqlite>,
    pre: &PrePush<'_>,
) -> Result<String, QueueError> {
    let cipher = proof_cipher(store, tx).await?;
    let desired = proof_digest(pre.target, pre.firmware, pre.desired)?;
    let baseline = proof_digest(pre.target, pre.firmware, pre.before)?;
    let mut frame = desired.to_vec();
    frame.push(if pre.before == pre.desired {
        NO_WRITE
    } else {
        WRITE_PENDING
    });
    frame.extend_from_slice(&baseline);
    Ok(cipher.encrypt(&frame))
}

async fn proof_cipher(
    store: &SecretStore,
    tx: &mut Transaction<'_, Sqlite>,
) -> Result<Fernet, QueueError> {
    let (_, _, key) = store
        .snapshot_keys(tx)
        .await
        .map_err(|_| QueueError::TransitionRejected)?;
    let keyed = Sha256::new()
        .chain_update(b"manager.ntp-readback.v1:")
        .chain_update(key.as_ref())
        .finalize();
    let key = Zeroizing::new(URL_SAFE.encode(keyed));
    Fernet::new(&key).ok_or(QueueError::TransitionRejected)
}

fn proof_digest(
    target: &Target<'_>,
    firmware: &str,
    document: &Value,
) -> Result<[u8; 32], QueueError> {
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
    Ok(Sha256::digest(frame.as_slice()).into())
}

pub(super) async fn verify_readback(
    tx: &mut Transaction<'_, Sqlite>,
    target_id: i64,
    now: i64,
    encrypted: &str,
    post: PostPush<'_>,
) -> Result<Option<(i64, bool)>, QueueError> {
    if !matches_inventory(tx, target_id, post.target, post.firmware).await? {
        return Ok(None);
    }
    let cipher = proof_cipher(post.store, tx).await?;
    let Ok(expected) = cipher.decrypt(encrypted) else {
        return Ok(None);
    };
    let Some((desired, [state, baseline @ ..])) = expected.split_first_chunk::<32>() else {
        return Ok(None);
    };
    if desired != &proof_digest(post.target, post.firmware, &post.document)? {
        return Ok(None);
    }
    if !matches!(baseline.len(), 0 | 32) {
        return Ok(None);
    }
    let Value::Object(export) = post.document else {
        return Ok(None);
    };
    let snapshot = snapshot(post.store, tx, target_id, now, export).await?;
    Ok(Some((snapshot, *state == NO_WRITE)))
}

/// Send one approved restore patch once, under its bound permit.
/// While dispatch is closed this returns Held before any bytes and the
/// send closure is never called.
pub(super) fn dispatch_restore_once(
    permit: &mut DispatchPermit,
    digest: [u8; 32],
    patch: &BTreeMap<String, Value>,
    send: impl FnOnce(&BTreeMap<String, Value>) -> Result<(), SendError>,
) -> ApplyOutcome {
    if !RESTORE_DISPATCH_OPEN {
        return ApplyOutcome::Held(ApplyHold::PartialApplyUnproven);
    }
    if permit.consume_restore(digest).is_err() {
        return ApplyOutcome::Held(ApplyHold::PermitDenied(
            "restore permit mismatch or already consumed".into(),
        ));
    }
    match send(patch) {
        Ok(()) => ApplyOutcome::Applied {
            fields: patch.len(),
        },
        Err(SendError::LostReply) => ApplyOutcome::Unknown(ApplyUnknown::LostReply),
        Err(SendError::Failed(why)) => ApplyOutcome::Unknown(ApplyUnknown::SendFailed(why)),
    }
}

pub(super) fn restore_patch_digest(
    target: &Target<'_>,
    firmware: &str,
    patch: &BTreeMap<String, Value>,
) -> Result<[u8; 32], QueueError> {
    let frame = Zeroizing::new(
        serde_json::to_vec(&(
            target.address,
            target.approved_pin,
            &target.expected.model,
            target.expected.role,
            &target.expected.verified_serial,
            firmware,
            patch,
        ))
        .map_err(|_| QueueError::TransitionRejected)?,
    );
    Ok(Sha256::digest(frame.as_slice()).into())
}

pub(super) async fn capture_restore_proof(
    store: &SecretStore,
    tx: &mut Transaction<'_, Sqlite>,
    pre: &RestorePre<'_>,
) -> Result<String, QueueError> {
    if pre.patch.is_empty() {
        return Err(QueueError::TransitionRejected);
    }
    let cipher = proof_cipher(store, tx).await?;
    let mut frame = RESTORE_MAGIC.to_vec();
    frame.extend_from_slice(&restore_patch_digest(pre.target, pre.firmware, pre.patch)?);
    Ok(cipher.encrypt(&frame))
}

pub(super) async fn verify_restore_readback(
    tx: &mut Transaction<'_, Sqlite>,
    target_id: i64,
    now: i64,
    encrypted: &str,
    post: RestorePost<'_>,
) -> Result<Option<(i64, bool)>, QueueError> {
    if !matches_inventory(tx, target_id, post.target, post.firmware).await? {
        return Ok(None);
    }
    let cipher = proof_cipher(post.store, tx).await?;
    let Ok(frame) = cipher.decrypt(encrypted) else {
        return Ok(None);
    };
    let Some(expected) = frame.strip_prefix(RESTORE_MAGIC) else {
        return Ok(None);
    };
    if expected != restore_patch_digest(post.target, post.firmware, post.patch)? {
        return Ok(None);
    }
    if post
        .patch
        .iter()
        .any(|(path, value)| post.document.pointer(path) != Some(value))
    {
        return Ok(None);
    }
    let Value::Object(export) = post.document else {
        return Ok(None);
    };
    let snapshot = snapshot(post.store, tx, target_id, now, export).await?;
    Ok(Some((snapshot, false)))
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
