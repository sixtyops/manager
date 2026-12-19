use std::time::Duration;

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
    tachyon::write::{SafeFields, prepare_config, prepare_ntp, read_ntp_document},
};

#[path = "release.rs"]
mod release;

use super::{ClaimAudit, ClockReading, DispatchFence, Lease, Queue, QueueError, ResultEvidence};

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
        self.execute_tachyon_config_checked(
            store,
            lease,
            target_id,
            fence,
            target,
            credential,
            firmware,
            &SafeFields {
                ntp: Some(server.into()),
                ..SafeFields::default()
            },
            clock,
            on_operation,
            check,
        )
        .await
    }

    #[expect(
        clippy::too_many_arguments,
        reason = "Keep the lease, approved fields and pinned device inputs explicit"
    )]
    #[expect(
        clippy::too_many_lines,
        reason = "Keep permit, dry-run verification and dispatch in execution order"
    )]
    pub(crate) async fn execute_tachyon_config_checked(
        &self,
        store: &SecretStore,
        lease: &Lease,
        target_id: i64,
        fence: &DispatchFence<'_>,
        target: &Target<'_>,
        credential: &Credential<'_>,
        firmware: &str,
        fields: &SafeFields,
        clock: impl Fn() -> ClockReading,
        on_operation: impl Fn(&'static str, Option<ReadError>),
        check: impl Fn(&Value, &Value) -> bool,
    ) -> Result<bool, QueueError> {
        let server = fields
            .ntp
            .as_deref()
            .ok_or(QueueError::TransitionRejected)?;
        on_operation("prepare NTP write", None);
        let preflight = Target {
            deadline: request_deadline(target, lease, clock()),
            ..*target
        };
        let prepared = timeout_at(preflight.deadline, async {
            if fields.syslog.is_none() && fields.snmp_community.is_none() {
                prepare_ntp(target_id, &preflight, credential, firmware, server).await
            } else {
                prepare_config(target_id, &preflight, credential, firmware, fields).await
            }
        })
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
        Role::Router | Role::Switch => return Ok(false),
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

#[cfg(test)]
mod tests {
    use crate::read_contract::{ExpectedIdentity, Role, Target};

    use super::matches_inventory;

    #[tokio::test]
    async fn config_fence_rejects_a_switch_that_otherwise_matches() {
        let pool = sqlx::SqlitePool::connect("sqlite::memory:").await.unwrap();
        crate::bootstrap::storage::MIGRATIONS
            .run(&pool)
            .await
            .unwrap();
        sqlx::raw_sql(
            "INSERT INTO sites (id, name) VALUES (1, 'test');
             INSERT INTO secret_versions VALUES ('fixture', 1, 'verified', 1, 'fixture');
             INSERT INTO secret_versions VALUES ('switch', 1, 'verified', 1, 'switch');
             INSERT INTO devices (id, ip, site_id, vendor, model, role, secret_id, secret_version,
                                  verified_serial, firmware_version, pinned_fingerprint)
             VALUES (1, '192.0.2.1', 1, 'tachyon', 'TNA-301', 'ap', 'fixture', 1,
                     'serial-1', '1.12.9.54736', zeroblob(32)),
                    (2, '192.0.2.2', 1, 'tachyon', 'TNS-100', 'switch', 'switch', 1,
                     'serial-2', '1.12.9.54736', zeroblob(32));",
        )
        .execute(&pool)
        .await
        .unwrap();
        let mut tx = pool.begin().await.unwrap();
        for (id, ip, model, role, serial, expected) in [
            (1, "192.0.2.1", "TNA-301", Role::Ap, "serial-1", true),
            (2, "192.0.2.2", "TNS-100", Role::Switch, "serial-2", false),
        ] {
            let identity = ExpectedIdentity {
                model: model.into(),
                role,
                verified_serial: Some(serial.into()),
            };
            let target = Target {
                address: format!("{ip}:443").parse().unwrap(),
                approved_pin: Some([0; 32]),
                expected: &identity,
                deadline: tokio::time::Instant::now() + std::time::Duration::from_secs(5),
            };
            assert_eq!(
                matches_inventory(&mut tx, id, &target, "1.12.9.54736")
                    .await
                    .unwrap(),
                expected,
                "{model}"
            );
        }
    }
}
