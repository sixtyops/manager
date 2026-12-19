//! Vendor-neutral fenced config apply engine.
//!
//! A [`ConfigApplyDriver`] reads, patches, dry-runs, sends and reads back one
//! vendor's full config document. The engine owns the permit, lease, pre-push
//! and post-push snapshots, encrypted digests, audit and recovery.

use std::{future::Future, net::SocketAddr, time::Duration};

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
};

use super::{
    AttemptOutcome, ClaimAudit, ClockReading, DispatchFence, DispatchPermit, Lease, Queue,
    QueueError,
};

pub(super) enum ResultEvidence<'a> {
    Known(AttemptOutcome),
    Readback(PostPush<'a>),
}

/// Inventory rule that every permit, result and release re-checks.
#[derive(Clone, Copy)]
pub(super) struct Inventory {
    pub(super) vendor: &'static str,
    pub(super) address_allowed: fn(SocketAddr) -> bool,
}

/// Vendor side of one fenced config push.
pub(super) trait ConfigApplyDriver: Sync {
    type Prepared: PreparedApply + Send;

    const INVENTORY: Inventory;

    /// Canonical digest of the exact patch used to prepare the document.
    fn approval_key(&self) -> [u8; 32];

    /// Read the full config document over the pinned session.
    fn read(
        &self,
        target: &Target<'_>,
        credential: &Credential<'_>,
        firmware: &str,
    ) -> impl Future<Output = Result<Value, ReadError>> + Send;

    /// Read the baseline and build the full desired document.
    fn prepare(
        &self,
        target_id: i64,
        target: &Target<'_>,
        credential: &Credential<'_>,
        firmware: &str,
    ) -> impl Future<Output = Result<Self::Prepared, ReadError>> + Send;
}

/// A baseline and desired document bound to one device session.
pub(super) trait PreparedApply {
    fn before(&self) -> &Value;
    fn desired(&self) -> &Value;
    /// Ask the device to validate the desired document without applying it.
    fn validate(&self) -> impl Future<Output = Result<(), ReadError>> + Send;
    /// Send the desired document. Only a permit for this target may send.
    fn send(self, permit: DispatchPermit) -> impl Future<Output = Result<(), ReadError>> + Send;
}

pub(super) struct PrePush<'a> {
    pub(super) inventory: Inventory,
    pub(super) target: &'a Target<'a>,
    pub(super) firmware: &'a str,
    pub(super) patch_digest: [u8; 32],
    pub(super) before: &'a Value,
    pub(super) desired: &'a Value,
}

impl PrePush<'_> {
    pub(super) async fn matches_inventory(
        &self,
        tx: &mut Transaction<'_, Sqlite>,
        id: i64,
    ) -> Result<bool, QueueError> {
        matches_inventory(tx, id, self.inventory, self.target, self.firmware).await
    }
}

pub(super) struct PostPush<'a> {
    pub(super) inventory: Inventory,
    pub(super) store: &'a SecretStore,
    pub(super) target: &'a Target<'a>,
    pub(super) firmware: &'a str,
    pub(super) document: Value,
}

const WRITE_PENDING: u8 = 0;
const NO_WRITE: u8 = 1;

impl<A: ClaimAudit> Queue<A> {
    /// Apply the driver's desired document and verify the full readback.
    /// A failed dry run or unconfirmed readback keeps the AP reserved.
    #[expect(
        clippy::too_many_arguments,
        reason = "Keep the lease, driver and pinned device inputs explicit"
    )]
    #[expect(
        clippy::too_many_lines,
        reason = "Keep permit, dry-run verification and dispatch in execution order"
    )]
    pub(super) async fn execute_config<D: ConfigApplyDriver>(
        &self,
        driver: &D,
        store: &SecretStore,
        lease: &Lease,
        target_id: i64,
        fence: &DispatchFence<'_>,
        target: &Target<'_>,
        credential: &Credential<'_>,
        firmware: &str,
        clock: impl Fn() -> ClockReading,
        on_operation: impl Fn(&'static str, Option<ReadError>),
        check: impl Fn(&Value, &Value) -> bool,
    ) -> Result<bool, QueueError> {
        on_operation("prepare config write", None);
        let preflight = Target {
            deadline: request_deadline(target, lease, clock()),
            ..*target
        };
        let prepared = timeout_at(
            preflight.deadline,
            driver.prepare(target_id, &preflight, credential, firmware),
        )
        .await
        .unwrap_or(Err(ReadError::Deadline))
        .map_err(|error| {
            on_operation("prepare config write", Some(error));
            QueueError::TransitionRejected
        })?;
        if !check(prepared.before(), prepared.desired()) {
            on_operation("hold after failed preflight", None);
            self.hold_before_dispatch(lease, &clock).await?;
            on_operation("check bench preflight", None);
            return Ok(false);
        }
        let pre = PrePush {
            inventory: D::INVENTORY,
            target,
            firmware,
            patch_digest: driver.approval_key(),
            before: prepared.before(),
            desired: prepared.desired(),
        };
        on_operation("grant write permit", None);
        let permit = self
            .grant_with_capture(store, lease, target_id, fence, &clock, Some(&pre))
            .await?;
        let attempt = (target_id, permit.attempt_id());
        if prepared.before() != prepared.desired() {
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
            let current =
                match read_after_write(driver, target, lease, &clock, credential, firmware).await {
                    Ok(current) => current,
                    Err(error) => {
                        on_operation("verify dry run readback", Some(error));
                        self.release_for_recovery(lease, &clock).await?;
                        return Ok(false);
                    }
                };
            if current == *prepared.desired() {
                on_operation("record config applied during dry run", None);
                let post = PostPush {
                    inventory: D::INVENTORY,
                    store,
                    target,
                    firmware,
                    document: current,
                };
                return self
                    .record_result(lease, attempt, ResultEvidence::Readback(post), clock)
                    .await;
            }
            if let Err(error) = validation {
                on_operation("dry run", Some(error));
                self.release_for_recovery(lease, &clock).await?;
                return Ok(false);
            }
            if current != *prepared.before() {
                return Ok(false);
            }
            on_operation("recheck write permit", None);
            if !self
                .can_apply_after_dry_run(store, lease, &permit, &pre, &clock)
                .await?
                || !check(prepared.before(), prepared.desired())
            {
                return Ok(false);
            }
            on_operation("send config write", None);
            let deadline = request_deadline(target, lease, clock());
            if Instant::now() >= deadline {
                on_operation("send config write", Some(ReadError::Deadline));
                return Ok(false);
            }
            let _ = timeout_at(deadline, prepared.send(permit)).await;
        }
        self.verify_dispatch(
            driver,
            store,
            lease,
            attempt,
            target,
            credential,
            firmware,
            clock,
            on_operation,
        )
        .await
    }

    /// The full readback also checks reachability. A lost session leaves the attempt pending.
    #[expect(
        clippy::too_many_arguments,
        reason = "Verify the exact dispatched attempt with the original pinned inputs"
    )]
    pub(super) async fn verify_dispatch<D: ConfigApplyDriver>(
        &self,
        driver: &D,
        store: &SecretStore,
        lease: &Lease,
        attempt: (i64, i64),
        target: &Target<'_>,
        credential: &Credential<'_>,
        firmware: &str,
        clock: impl Fn() -> ClockReading,
        on_operation: impl Fn(&'static str, Option<ReadError>),
    ) -> Result<bool, QueueError> {
        on_operation("verify write readback", None);
        let document =
            match read_after_write(driver, target, lease, &clock, credential, firmware).await {
                Ok(document) => document,
                Err(error) => {
                    on_operation("verify write readback", Some(error));
                    self.release_for_recovery(lease, clock).await?;
                    return Ok(false);
                }
            };
        let post = PostPush {
            inventory: D::INVENTORY,
            store,
            target,
            firmware,
            document,
        };
        self.record_result(lease, attempt, ResultEvidence::Readback(post), clock)
            .await
    }

    /// Resolve an outstanding attempt by reading the full document.
    /// Returns true when readback matches the desired document.
    #[expect(
        clippy::too_many_arguments,
        reason = "Keep the lease, driver and pinned device inputs explicit"
    )]
    pub(super) async fn recover_config<D: ConfigApplyDriver>(
        &self,
        driver: &D,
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
        let Ok(document) = read_with_deadline(driver, &target, credential, firmware).await else {
            return Ok(false);
        };
        let post = PostPush {
            inventory: D::INVENTORY,
            store,
            target: &target,
            firmware,
            document,
        };
        let resolved = self
            .record_result(lease, attempt, ResultEvidence::Readback(post), &clock)
            .await?;
        if !resolved {
            self.release_for_recovery(lease, clock).await?;
        }
        Ok(resolved)
    }

    async fn release_for_recovery(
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

async fn read_after_write<D: ConfigApplyDriver>(
    driver: &D,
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
        let result = read_with_deadline(driver, &attempt, credential, firmware).await;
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

pub(super) async fn read_with_deadline<D: ConfigApplyDriver>(
    driver: &D,
    target: &Target<'_>,
    credential: &Credential<'_>,
    firmware: &str,
) -> Result<Value, ReadError> {
    if Instant::now() >= target.deadline {
        return Err(ReadError::Deadline);
    }
    timeout_at(target.deadline, driver.read(target, credential, firmware))
        .await
        .unwrap_or(Err(ReadError::Deadline))
}

/// SAFETY INVARIANT: write only to a registered model with proven config
/// write support, in an AP or CPE role, at the pinned inventory identity.
pub(super) async fn matches_inventory(
    tx: &mut Transaction<'_, Sqlite>,
    id: i64,
    inventory: Inventory,
    target: &Target<'_>,
    firmware: &str,
) -> Result<bool, QueueError> {
    let role = match target.expected.role {
        Role::Ap => "ap",
        Role::Cpe => "cpe",
        Role::Router | Role::Switch => return Ok(false),
    };
    let proven = crate::devices::registry::find_model(inventory.vendor, &target.expected.model)
        .is_some_and(|spec| {
            spec.supports_config_write && spec.roles.contains(&target.expected.role)
        });
    if !proven || !(inventory.address_allowed)(target.address) {
        return Ok(false);
    }
    Ok(sqlx::query_scalar(
        "SELECT EXISTS(SELECT 1 FROM devices WHERE id = ? AND ip = ? AND vendor = ? COLLATE NOCASE
         AND model = ? COLLATE NOCASE AND role = ? AND verified_serial = ?
         AND firmware_version = ? AND pinned_fingerprint = ?)",
    )
    .bind(id)
    .bind(target.address.ip().to_canonical().to_string())
    .bind(inventory.vendor)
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

pub(super) async fn proof_cipher(
    store: &SecretStore,
    tx: &mut Transaction<'_, Sqlite>,
) -> Result<Fernet, QueueError> {
    let (_, _, key) = store
        .snapshot_keys(tx)
        .await
        .map_err(|_| QueueError::TransitionRejected)?;
    // Keep the original label so open attempts still decrypt.
    let keyed = Sha256::new()
        .chain_update(b"manager.ntp-readback.v1:")
        .chain_update(key.as_ref())
        .finalize();
    let key = Zeroizing::new(URL_SAFE.encode(keyed));
    Fernet::new(&key).ok_or(QueueError::TransitionRejected)
}

pub(super) fn proof_digest(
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
    if !matches_inventory(tx, target_id, post.inventory, post.target, post.firmware).await? {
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
