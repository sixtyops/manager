use sqlx::{Sqlite, Transaction};

use crate::{
    auth::Admin,
    queue::{ClaimAudit, ClockReading, Lease, Queue, QueueError},
    read_contract::{self, Fingerprint, Identity, ReadError},
};

use super::{DeviceInput, Inventory, InventoryError, Role};

const VERIFIED_POLL_INTERVAL_SECONDS: i64 = 88;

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
    Verified(Identity),
    TrustPending(Fingerprint),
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
    model: String,
    role: Role,
    secret_id: String,
    verified_serial: Option<String>,
    pinned: bool,
    observed_at: Option<i64>,
    now: i64,
}

impl CurrentDevice {
    fn verifies(&self, identity: &Identity) -> bool {
        self.pinned
            && self.model.eq_ignore_ascii_case(&identity.model)
            && matches!(
                (&self.role, identity.role),
                (Role::Ap, read_contract::Role::Ap) | (Role::Cpe, read_contract::Role::Cpe)
            )
            && !identity.serial.is_empty()
            && !identity.firmware.is_empty()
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
        input: &DeviceInput,
    ) -> sqlx::Result<()> {
        sqlx::query(
            "UPDATE devices SET measured_status = NULL, observed_at = NULL, last_seen_at = NULL,
                 verified_serial = NULL, firmware_version = NULL, last_error = NULL,
                 pinned_fingerprint = NULL, pending_fingerprint = NULL,
                 pin_approved_by = NULL, pin_approved_at = NULL, last_poll_operation_key = NULL
             WHERE id = ? AND (ip != ? OR vendor != ? COLLATE NOCASE
                 OR model != ? COLLATE NOCASE OR role != ?)",
        )
        .bind(id)
        .bind(input.ip.to_canonical().to_string())
        .bind(input.vendor.trim())
        .bind(input.model.trim())
        .bind(input.role)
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
        .bind(input.ip.to_canonical().to_string())
        .bind(input.vendor.trim())
        .bind(input.model.trim())
        .bind(input.role)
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
        let write = if matches!(result, PollResult::Verified(_)) {
            Some(self.store.writes.lock().await)
        } else {
            None
        };
        let mut tx = self.store.database.begin_with("BEGIN IMMEDIATE").await?;
        let current: Option<CurrentDevice> = sqlx::query_as(
            "SELECT model, role, secret_id, verified_serial, observed_at,
                 pinned_fingerprint IS NOT NULL AS pinned, unixepoch() AS now
             FROM devices WHERE id = ? AND poll_revision = ? AND site_id = ?
                 AND ip = ? AND secret_version = ? AND vendor = 'tachyon' COLLATE NOCASE",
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
            (Some(device), PollResult::Verified(identity)) if device.verifies(identity) => {
                Some((device, identity))
            }
            _ => None,
        };
        let Some(key) = queue
            .finish_poll(&mut tx, lease, fence.device_id, proof.is_some(), read_clock)
            .await?
        else {
            return Ok(PollCommit::default());
        };
        if let Some((device, _)) = proof {
            self.store
                .verify_secret_in(&mut tx, &device.secret_id, fence.secret_version)
                .await
                .map_err(InventoryError::from)?;
        }
        if current.is_some() {
            Self::write_poll_observation(
                &mut tx,
                fence.device_id,
                &key,
                observed_at,
                result,
                proof.map(|(_, identity)| identity),
            )
            .await?;
            if let Some((_, identity)) = proof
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
        proof: Option<&Identity>,
    ) -> sqlx::Result<()> {
        let (error, pending) = match result {
            PollResult::Verified(_) => (proof.is_none().then(|| "identity_mismatch".into()), None),
            PollResult::TrustPending(pin) => (Some("trust_pending".into()), Some(pin.as_slice())),
            PollResult::CertificateChanged(pin) => (
                Some("certificate_changed".into()),
                pin.as_ref().map(Fingerprint::as_slice),
            ),
            PollResult::Failed(error) => (Some(error.to_string()), None),
        };
        let clear_pin = matches!(
            result,
            PollResult::TrustPending(_)
                | PollResult::CertificateChanged(_)
                | PollResult::Failed(ReadError::CertificateChanged)
        );
        Self::write_status(tx, id, proof.is_some(), at).await?;
        sqlx::query(
            "UPDATE devices SET last_poll_operation_key = ?1, last_error = ?2, pending_fingerprint = ?3,
                 verified_serial = COALESCE(?4, verified_serial),
                 firmware_version = COALESCE(?5, firmware_version),
                 next_poll_at = CASE WHEN ?7 THEN ?8 ELSE unixepoch() + ?6 END,
                 pinned_fingerprint = CASE WHEN NOT ?9 THEN pinned_fingerprint END,
                 pin_approved_by = CASE WHEN NOT ?9 THEN pin_approved_by END,
                 pin_approved_at = CASE WHEN NOT ?9 THEN pin_approved_at END WHERE id = ?10",
        )
        .bind(key)
        .bind(error)
        .bind(pending)
        .bind(proof.map(|identity| &identity.serial))
        .bind(proof.map(|identity| &identity.firmware))
        .bind(if proof.is_some() { VERIFIED_POLL_INTERVAL_SECONDS } else { 120 })
        .bind(proof.is_some())
        .bind(verified_poll_due_at(at))
        .bind(clear_pin)
        .bind(id)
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

    /// Approve the exact pending certificate with the authenticated admin's audit identity.
    pub(crate) async fn approve_poll_pin(
        &self,
        admin: &Admin,
        id: i64,
        pin: &Fingerprint,
    ) -> Result<(), InventoryError> {
        let mut tx = self.store.database.begin_with("BEGIN IMMEDIATE").await?;
        let updated = sqlx::query(
            "UPDATE devices SET pinned_fingerprint = ?1, pending_fingerprint = NULL,
                 pin_approved_by = ?2, pin_approved_at = unixepoch(),
                 poll_revision = poll_revision + 1, next_poll_at = 0
             WHERE id = ?3 AND vendor = 'tachyon' COLLATE NOCASE AND pending_fingerprint = ?1",
        )
        .bind(pin.as_slice())
        .bind(admin.name())
        .bind(id)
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
