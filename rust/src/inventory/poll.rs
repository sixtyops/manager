use sqlx::SqliteConnection;

use crate::{
    auth::InventoryActor,
    queue::{Lease, PollAudit, Queue, QueueError},
    read_contract::{Fingerprint, Identity},
    recovery::StoreError,
};

use super::{Inventory, InventoryError, status::Status};

#[derive(sqlx::FromRow)]
pub(crate) struct PollDevice {
    pub id: i64,
    pub ip: String,
    pub site_id: i64,
    pub revision: i64,
    pub model: String,
    pub role: String,
    pub secret_id: String,
    pub secret_version: i64,
    pub pending_secret: bool,
    pub verified_serial: Option<String>,
    pub pinned_fingerprint: Option<Vec<u8>>,
}

pub(crate) enum PollResult {
    Verified { identity: Identity, timestamp: i64 },
    TrustPending(Fingerprint),
    CertificateChanged(Option<Fingerprint>),
    Failed(String),
}

#[derive(Debug, thiserror::Error)]
pub(crate) enum PollCommitError {
    #[error(transparent)]
    Database(#[from] sqlx::Error),
    #[error(transparent)]
    Queue(#[from] QueueError),
    #[error(transparent)]
    Secret(#[from] StoreError),
}

impl Inventory {
    pub(crate) async fn due_polls(&self, after: i64) -> sqlx::Result<Vec<PollDevice>> {
        sqlx::query_as(
            "SELECT d.id, d.ip, d.site_id, d.poll_revision AS revision, d.model, d.role,
                    d.secret_id, d.secret_version, s.state = 'pending' AS pending_secret,
                    d.verified_serial, d.pinned_fingerprint
             FROM devices d JOIN secret_versions s
               ON s.secret_id = d.secret_id AND s.version = d.secret_version
             WHERE d.id > ? AND lower(d.vendor) = 'tachyon' AND lower(d.model) GLOB 'tna-[0-9]*'
               AND d.pending_fingerprint IS NULL AND d.next_poll_at <= unixepoch()
               AND s.state IN ('pending', 'verified')
             ORDER BY d.id LIMIT 16",
        )
        .bind(after)
        .fetch_all(&self.store.database)
        .await
    }

    pub(crate) async fn poll_credential(
        &self,
        device: &PollDevice,
    ) -> Result<zeroize::Zeroizing<Vec<u8>>, StoreError> {
        self.store
            .secret_for_poll(
                &device.secret_id,
                device.secret_version,
                device.pending_secret,
            )
            .await
    }

    pub(crate) async fn record_poll_status(
        &self,
        queue: &Queue<PollAudit>,
        lease: &Lease,
        device: &PollDevice,
        result: &PollResult,
    ) -> Result<bool, PollCommitError> {
        let proof = match result {
            PollResult::Verified {
                identity,
                timestamp,
            } => Some((identity, *timestamp)),
            _ => None,
        };
        let _write = if proof.is_some() && device.pending_secret {
            Some(self.store.writes.lock().await)
        } else {
            None
        };
        let mut tx = self.store.database.begin_with("BEGIN IMMEDIATE").await?;
        let now = crate::polling::clock();
        let timestamp = proof.map_or(now.utc_ms / 1000, |(_, at)| at.min(now.utc_ms / 1000));
        let current: bool = sqlx::query_scalar(
            "SELECT EXISTS(SELECT 1 FROM devices WHERE id = ? AND poll_revision = ?
             AND site_id = ? AND ip = ? AND secret_id = ? AND secret_version = ?
             AND (observed_at IS NULL OR observed_at <= ?))",
        )
        .bind(device.id)
        .bind(device.revision)
        .bind(device.site_id)
        .bind(&device.ip)
        .bind(&device.secret_id)
        .bind(device.secret_version)
        .bind(timestamp)
        .fetch_one(&mut *tx)
        .await?;
        if !queue
            .finish_poll(&mut tx, lease, device.id, current && proof.is_some(), now)
            .await?
        {
            return Ok(false);
        }
        if current {
            if proof.is_some() && device.pending_secret {
                self.store
                    .verify_secret_in(&mut tx, &device.secret_id, device.secret_version)
                    .await?;
            }
            let (error, pending) = match result {
                PollResult::TrustPending(pin) => (Some("trust_pending"), Some(pin.as_slice())),
                PollResult::CertificateChanged(pin) => (
                    Some("certificate_changed"),
                    pin.as_ref().map(Fingerprint::as_slice),
                ),
                PollResult::Failed(code) => (Some(code.as_str()), None),
                PollResult::Verified { .. } => (None, None),
            };
            sqlx::query(
                "UPDATE devices SET measured_status = ?1, observed_at = ?2, last_error = ?3,
                 pending_fingerprint = ?4, last_seen_at = CASE WHEN ?3 IS NULL THEN ?2 ELSE last_seen_at END,
                 verified_serial = COALESCE(?5, verified_serial), firmware_version = COALESCE(?6, firmware_version),
                 next_poll_at = ?7,
                 pinned_fingerprint = CASE WHEN ?3 = 'certificate_changed' THEN NULL ELSE pinned_fingerprint END,
                 pin_approved_by = CASE WHEN ?3 = 'certificate_changed' THEN NULL ELSE pin_approved_by END,
                 pin_approved_at = CASE WHEN ?3 = 'certificate_changed' THEN NULL ELSE pin_approved_at END
                 WHERE id = ?8",
            )
            .bind(if proof.is_some() { Status::Online } else { Status::Offline })
            .bind(timestamp)
            .bind(error)
            .bind(pending)
            .bind(proof.map(|(identity, _)| &identity.serial))
            .bind(proof.map(|(identity, _)| &identity.firmware))
            .bind(now.utc_ms / 1000 + if proof.is_some() { 90 } else { 120 })
            .bind(device.id)
            .execute(&mut *tx)
            .await?;
        }
        tx.commit().await?;
        queue.forget_poll(lease).await;
        if current {
            self.revision.send_replace(());
        }
        Ok(current)
    }

    pub(super) async fn approve_poll_pin(
        &self,
        actor: &InventoryActor,
        id: i64,
        pin: &Fingerprint,
    ) -> Result<(), InventoryError> {
        let admin = actor.admin_name().ok_or(InventoryError::Forbidden)?;
        let mut tx = self.store.database.begin_with("BEGIN IMMEDIATE").await?;
        let pending: Option<Vec<u8>> = sqlx::query_scalar(
            "SELECT pending_fingerprint FROM devices WHERE id = ? AND lower(vendor) = 'tachyon'",
        )
        .bind(id)
        .fetch_optional(&mut *tx)
        .await?
        .ok_or(InventoryError::Missing)?;
        if pending.as_deref() != Some(pin.as_slice()) {
            return Err(InventoryError::Conflict);
        }
        Self::set_poll_pin(&mut tx, id, pin, admin).await?;
        actor.record(&mut tx, "device.pin_approved", id).await?;
        tx.commit().await?;
        Ok(())
    }

    pub(super) async fn set_poll_pin(
        conn: &mut SqliteConnection,
        id: i64,
        pin: &Fingerprint,
        admin: &str,
    ) -> sqlx::Result<()> {
        sqlx::query(
            "UPDATE devices SET pinned_fingerprint = ?, pending_fingerprint = NULL,
             pin_approved_by = ?, pin_approved_at = unixepoch(),
             poll_revision = poll_revision + 1, next_poll_at = 0 WHERE id = ?",
        )
        .bind(pin.as_slice())
        .bind(admin)
        .bind(id)
        .execute(conn)
        .await?;
        Ok(())
    }

    pub(super) async fn poll_has_observation(&self, id: i64) -> sqlx::Result<bool> {
        sqlx::query_scalar("SELECT observed_at IS NOT NULL FROM devices WHERE id = ?")
            .bind(id)
            .fetch_optional(&self.store.database)
            .await
            .map(|observed| observed.unwrap_or(false))
    }
}
