use sqlx::{Sqlite, Transaction};

use crate::{
    auth::Admin,
    queue::{ClaimAudit, ClockReading, Lease, Queue, QueueError},
    read_contract::{self, DiscoveredIdentity, Fingerprint, Identity, ReadError},
};

use super::{Inventory, InventoryError, Role, Transport, probe::Endpoint};

const VERIFIED_POLL_INTERVAL_SECONDS: i64 = 88;
const FAILED_POLL_INTERVAL_SECONDS: i64 = 120;
/// A device that has never verified and fails authentication backs off
/// for 24 hours instead of retrying every 120 seconds with credentials
/// the device already rejected. Editing the device (`SaveDevice`)
/// resets `next_poll_at` to 0, so a credential rotation retries at once.
const UNVERIFIED_AUTH_FAILED_POLL_BACKOFF_SECONDS: i64 = 86_400;

const MAX_DEVICE_TEXT_CHARS: usize = 255;

pub(crate) fn valid_device_text(value: &str) -> bool {
    !value.is_empty()
        && value.chars().take(MAX_DEVICE_TEXT_CHARS + 1).count() <= MAX_DEVICE_TEXT_CHARS
        && !value.chars().any(|ch| ch.is_ascii_control())
}

fn verified_poll_due_at(observed_at: i64) -> i64 {
    observed_at + VERIFIED_POLL_INTERVAL_SECONDS
}

pub(crate) struct PollFence<'a> {
    pub device_id: i64,
    pub revision: i64,
    pub site_id: i64,
    pub ip: &'a str,
    pub secret_version: i64,
}

pub(crate) enum PollResult {
    Verified {
        identity: Identity,
        discovered: Option<DiscoveredIdentity>,
    },
    TrustPending(Fingerprint),
    SshTrustPending(Fingerprint),
    CertificateChanged(Option<Fingerprint>),
    Failed(ReadError),
}

#[derive(Debug, Default, PartialEq, Eq)]
pub(crate) struct PollCommit {
    pub applied: bool,
    pub verified: bool,
}

#[derive(Debug, thiserror::Error)]
pub(crate) enum ObservationError {
    #[error(transparent)]
    Inventory(#[from] InventoryError),
    #[error(transparent)]
    Database(#[from] sqlx::Error),
    #[error(transparent)]
    Queue(#[from] QueueError),
    #[error("The database did not confirm the poll result commit for {operation_key}.")]
    UnconfirmedCommit {
        operation_key: String,
        #[source]
        source: sqlx::Error,
    },
}

#[derive(sqlx::FromRow)]
struct CurrentDevice {
    vendor: String,
    model: String,
    role: Role,
    secret_id: String,
    verified_serial: Option<String>,
    pinned: bool,
    observed_at: Option<i64>,
    now: i64,
}

impl CurrentDevice {
    fn verifies(&self, identity: &Identity, discovered: Option<&DiscoveredIdentity>) -> bool {
        if ![
            identity.model.as_str(),
            &identity.serial,
            &identity.firmware,
        ]
        .into_iter()
        .all(valid_device_text)
        {
            return false;
        }
        if self.vendor.eq_ignore_ascii_case("unknown") {
            // Pending-discovery placeholder: only a probe that identified a
            // real vendor may verify, and it replaces the placeholder once.
            return self.pinned
                && (self.role != Role::Router || identity.role == Role::Router)
                && discovered.is_some_and(|found| {
                    !found.vendor.trim().is_empty()
                        && !found.vendor.eq_ignore_ascii_case("unknown")
                        && found.model.eq_ignore_ascii_case(&identity.model)
                        && found.role == identity.role
                })
                && self
                    .verified_serial
                    .as_ref()
                    .is_none_or(|serial| serial == &identity.serial);
        }
        self.pinned
            && self.model.eq_ignore_ascii_case(&identity.model)
            && self.role == identity.role
            && self
                .verified_serial
                .as_ref()
                .is_none_or(|serial| serial == &identity.serial)
    }
}

impl Inventory {
    pub(super) async fn reset_replaced_device(
        tx: &mut Transaction<'_, Sqlite>,
        id: i64,
        ip: &str,
        vendor: &str,
        model: &str,
        role: Role,
    ) -> sqlx::Result<()> {
        sqlx::query(
            "WITH edited AS (
                 SELECT id AS edited_id, ip != ?2 AND pin_transport = 'ssh'
                     AND vendor = 'mikrotik' COLLATE NOCASE AND vendor = ?3 COLLATE NOCASE
                     AND model = ?4 COLLATE NOCASE AND role = ?5 AS ssh_move
                 FROM devices WHERE id = ?1
             )
             UPDATE devices SET measured_status = NULL, observed_at = NULL, last_seen_at = NULL,
                 verified_serial = CASE WHEN ssh_move THEN verified_serial END,
                 pin_transport = CASE WHEN ssh_move THEN 'ssh' ELSE 'tls' END,
                 firmware_version = NULL, hostname = NULL, last_error = NULL,
                 pinned_fingerprint = NULL, pending_fingerprint = NULL,
                 pin_approved_by = NULL, pin_approved_at = NULL, last_poll_operation_key = NULL
             FROM edited WHERE id = edited_id AND (ip != ?2 OR vendor != ?3 COLLATE NOCASE
                 OR model != ?4 COLLATE NOCASE OR role != ?5)",
        )
        .bind(id)
        .bind(ip)
        .bind(vendor)
        .bind(model)
        .bind(role)
        .execute(&mut **tx)
        .await?;
        sqlx::query(
            "DELETE FROM device_radio_macs WHERE device_id = ? AND EXISTS (
                 SELECT 1 FROM devices WHERE id = ? AND (ip != ?
                     OR vendor != ? COLLATE NOCASE OR model != ? COLLATE NOCASE OR role != ?)
             )",
        )
        .bind(id)
        .bind(id)
        .bind(ip)
        .bind(vendor)
        .bind(model)
        .bind(role)
        .execute(&mut **tx)
        .await?;
        Ok(())
    }

    /// Commit a poll result and close its claim in the same transaction.
    /// Report whether the result updated inventory and verified the device.
    ///
    /// When the commit cannot be confirmed, retain the operation key and
    /// reconcile it with `read_poll_commit` before retrying the poll.
    pub(crate) async fn record_poll_status<A: ClaimAudit>(
        &self,
        queue: &Queue<A>,
        lease: &Lease,
        fence: &PollFence<'_>,
        observed_at: i64,
        result: &PollResult,
        read_clock: impl FnOnce() -> ClockReading,
    ) -> Result<PollCommit, ObservationError> {
        let write = if matches!(result, PollResult::Verified { .. }) {
            Some(self.store.writes.lock().await)
        } else {
            None
        };
        let mut tx = self.store.database.begin_with("BEGIN IMMEDIATE").await?;
        let current: Option<CurrentDevice> = sqlx::query_as(
            "SELECT vendor, model, role, secret_id, verified_serial, observed_at,
                 pinned_fingerprint IS NOT NULL AS pinned, unixepoch() AS now
             FROM devices WHERE id = ? AND poll_revision = ? AND site_id = ?
                 AND ip = ? AND secret_version = ?",
        )
        .bind(fence.device_id)
        .bind(fence.revision)
        .bind(fence.site_id)
        .bind(fence.ip)
        .bind(fence.secret_version)
        .fetch_optional(&mut *tx)
        .await?;
        if let Some(device) = &current {
            Self::validate_observed_at(observed_at, device.now)?;
        }
        // The live claim orders observations that finish in the same second.
        let current = current.filter(|device| {
            device
                .observed_at
                .is_none_or(|previous| previous <= observed_at)
        });
        let proof = match (current.as_ref(), result) {
            (
                Some(device),
                PollResult::Verified {
                    identity,
                    discovered,
                },
            ) if device.verifies(identity, discovered.as_ref()) => {
                Some((device, identity, discovered))
            }
            _ => None,
        };
        let Some(key) = queue
            .finish_poll(&mut tx, lease, fence.device_id, proof.is_some(), read_clock)
            .await?
        else {
            return Ok(PollCommit::default());
        };
        if let Some((device, _, _)) = proof {
            self.store
                .verify_secret_in(&mut tx, &device.secret_id, fence.secret_version)
                .await
                .map_err(InventoryError::from)?;
        }
        if current.is_some() {
            let failure_interval_seconds = match (current.as_ref(), result) {
                (Some(device), PollResult::Failed(ReadError::Authentication))
                    if device.verified_serial.is_none() =>
                {
                    UNVERIFIED_AUTH_FAILED_POLL_BACKOFF_SECONDS
                }
                _ => FAILED_POLL_INTERVAL_SECONDS,
            };
            Self::write_poll_observation(
                &mut tx,
                fence.device_id,
                &key,
                observed_at,
                result,
                proof.map(|(_, identity, discovered)| (identity, discovered.as_ref())),
                failure_interval_seconds,
            )
            .await?;
            if let Some((_, identity, _)) = proof
                && identity.role == read_contract::Role::Cpe
                && !identity.interface_macs.is_empty()
            {
                Self::write_interface_macs(&mut tx, fence.device_id, &identity.interface_macs)
                    .await?;
            }
        }
        tx.commit()
            .await
            .map_err(|source| ObservationError::UnconfirmedCommit {
                operation_key: key,
                source,
            })?;
        drop(write);
        queue.forget_poll(lease).await;
        let applied = current.is_some();
        if applied {
            self.publish_poll_observation();
        }
        Ok(PollCommit {
            applied,
            verified: proof.is_some(),
        })
    }

    pub(crate) fn publish_poll_observation(&self) {
        self.revision.send_replace(());
    }

    async fn write_poll_observation(
        tx: &mut Transaction<'_, Sqlite>,
        id: i64,
        key: &str,
        at: i64,
        result: &PollResult,
        proof: Option<(&Identity, Option<&DiscoveredIdentity>)>,
        failure_interval_seconds: i64,
    ) -> sqlx::Result<()> {
        let (error, pending) = match result {
            PollResult::Verified { .. } => {
                (proof.is_none().then(|| "identity_mismatch".into()), None)
            }
            PollResult::TrustPending(pin) | PollResult::SshTrustPending(pin) => {
                (Some("trust_pending".into()), Some(pin.as_slice()))
            }
            PollResult::CertificateChanged(pin) => (
                Some("certificate_changed".into()),
                pin.as_ref().map(Fingerprint::as_slice),
            ),
            PollResult::Failed(error) => (Some(error.to_string()), None),
        };
        let clear_pin = matches!(
            result,
            PollResult::TrustPending(_)
                | PollResult::SshTrustPending(_)
                | PollResult::CertificateChanged(_)
                | PollResult::Failed(ReadError::CertificateChanged)
        );
        Self::write_status(tx, id, proof.is_some(), at).await?;
        let (proof_identity, discovered) = proof.unzip();
        let discovered = discovered.flatten();
        sqlx::query(
            "UPDATE devices SET last_poll_operation_key = ?1, last_error = ?2, pending_fingerprint = ?3,
                 verified_serial = COALESCE(?4, verified_serial),
                 firmware_version = COALESCE(?5, firmware_version),
                 next_poll_at = CASE WHEN ?7 THEN ?8 ELSE unixepoch() + ?6 END,
                 pinned_fingerprint = CASE WHEN NOT ?9 THEN pinned_fingerprint END,
                 pin_approved_by = CASE WHEN NOT ?9 THEN pin_approved_by END,
                 pin_approved_at = CASE WHEN NOT ?9 THEN pin_approved_at END,
                 vendor = CASE WHEN lower(vendor) = 'unknown' AND ?11 THEN ?12 ELSE vendor END,
                 model = CASE WHEN lower(vendor) = 'unknown' AND ?11 THEN ?13 ELSE model END,
                 pin_transport = CASE WHEN ?15 THEN 'ssh' ELSE pin_transport END,
                 role = CASE WHEN ?15 THEN 'router'
                         WHEN lower(vendor) = 'unknown' AND ?11 THEN ?14 ELSE role END
             WHERE id = ?10",
        )
        .bind(key)
        .bind(error)
        .bind(pending)
        .bind(proof_identity.map(|identity| &identity.serial))
        .bind(proof_identity.map(|identity| &identity.firmware))
        .bind(if proof_identity.is_some() {
            VERIFIED_POLL_INTERVAL_SECONDS
        } else {
            failure_interval_seconds
        })
        .bind(proof_identity.is_some())
        .bind(verified_poll_due_at(at))
        .bind(clear_pin)
        .bind(id)
        .bind(discovered.is_some())
        .bind(discovered.map(|found| found.vendor.as_str()))
        .bind(discovered.map(|found| found.model.as_str()))
        .bind(discovered.map(|found| found.role))
        .bind(matches!(result, PollResult::SshTrustPending(_)))
        .execute(&mut **tx)
        .await?;
        Ok(())
    }

    async fn write_interface_macs(
        tx: &mut Transaction<'_, Sqlite>,
        device_id: i64,
        macs: &[String],
    ) -> sqlx::Result<()> {
        sqlx::query("DELETE FROM device_radio_macs WHERE device_id = ?")
            .bind(device_id)
            .execute(&mut **tx)
            .await?;
        for mac in macs {
            if !super::cpe_onboarding::is_usable_radio_mac(mac) {
                continue;
            }
            sqlx::query("INSERT INTO device_radio_macs (device_id, mac) VALUES (?, ?)")
                .bind(device_id)
                .bind(mac)
                .execute(&mut **tx)
                .await?;
        }
        Ok(())
    }

    /// Read the device and job in one snapshot after a lost commit response.
    /// A terminal job confirms whether the poll verified the device.
    pub(crate) async fn read_poll_commit<A: ClaimAudit>(
        &self,
        id: i64,
        key: &str,
    ) -> sqlx::Result<Option<PollCommit>> {
        let mut tx = self.store.database.begin().await?;
        let observed: bool = sqlx::query_scalar(
            "SELECT EXISTS(SELECT 1 FROM devices WHERE id = ? AND last_poll_operation_key = ?)",
        )
        .bind(id)
        .bind(key)
        .fetch_one(&mut *tx)
        .await?;
        let verified = Queue::<A>::poll_succeeded(&mut tx, key, id).await?;
        tx.rollback().await?;
        Ok(verified.map(|verified| PollCommit {
            applied: observed,
            verified,
        }))
    }

    /// Legacy requests can approve only TLS. A typed request must match the entire endpoint.
    pub(crate) async fn approve_poll_pin(
        &self,
        admin: &Admin,
        id: i64,
        pin: &Fingerprint,
        endpoint: Option<Endpoint>,
    ) -> Result<(), InventoryError> {
        let transport = endpoint
            .map(Endpoint::checked_transport)
            .transpose()?
            .unwrap_or(Transport::Tls);
        let address = endpoint.map(|value| value.ip.to_canonical().to_string());
        let mut tx = self.store.database.begin_with("BEGIN IMMEDIATE").await?;
        let updated = sqlx::query(
            "UPDATE devices SET pinned_fingerprint = ?1, pending_fingerprint = NULL,
                 pin_approved_by = ?2, pin_approved_at = unixepoch(),
                 poll_revision = poll_revision + 1, next_poll_at = 0
             WHERE id = ?3 AND pending_fingerprint = ?1 AND pin_transport = ?4 AND (?5 IS NULL OR ip = ?5)",
        )
        .bind(pin.as_slice())
        .bind(admin.name())
        .bind(id)
        .bind(transport)
        .bind(address)
        .execute(&mut *tx)
        .await?;
        if updated.rows_affected() == 0 {
            return Err(InventoryError::Conflict);
        }
        admin.record(&mut tx, "device.pin_approved", id).await?;
        tx.commit().await?;
        self.revision.send_replace(());
        Ok(())
    }
}

#[cfg(test)]
mod tests;
