//! Durable state for one device password rotation.
//!
//! SAFETY INVARIANT: `devices.secret_version` keeps the verified OLD version until
//! a fenced cutover proves NEW. Only a terminal state releases auth quarantine.

use serde::{Deserialize, Serialize};
use sqlx::{Sqlite, SqliteConnection, Transaction};
use zeroize::Zeroizing;

use super::{
    decrypt_secret,
    password::{DevicePassword, LocalSeed, PasswordError, PasswordSource, new_seed},
};
use crate::{
    devices::registry::{self, PasswordProfile},
    recovery::{SecretStore, StoreError},
};

/// SQL condition: device `$device` has an unresolved password rotation.
/// Callers must skip ordinary authentication to that device while it holds.
macro_rules! password_rotation_unresolved {
    ($device:literal) => {
        concat!(
            "EXISTS (SELECT 1 FROM password_rotations quarantine
                    WHERE quarantine.device_id=",
            $device,
            " AND quarantine.state IN ('staged','dispatched','recovery_pending'))"
        )
    };
}
pub(crate) use password_rotation_unresolved;

/// KDF purpose for the device admin login.
pub const ADMIN_PURPOSE: &str = "admin";
const UNRESOLVED: &str = "state IN ('staged', 'dispatched', 'recovery_pending')";
const DISPATCHED: &str = "state IN ('dispatched', 'recovery_pending')";

#[derive(Debug, thiserror::Error)]
pub enum RotationError {
    #[error(transparent)]
    Password(#[from] PasswordError),
    #[error("Verify the device identity and credential before rotation.")]
    Unverified,
    #[error("Resolve the open password rotation for this device first.")]
    Unresolved,
    #[error("The password rotation changed. Read its state again.")]
    Stale,
    #[error("The password probe budget is used up. Resolve the rotation manually.")]
    BudgetExhausted,
    #[error("Wait for the password probe cooldown to end.")]
    Cooldown,
    #[error(transparent)]
    Store(#[from] StoreError),
}

impl From<sqlx::Error> for RotationError {
    fn from(error: sqlx::Error) -> Self {
        Self::Store(error.into())
    }
}

/// Inputs for one staged rotation.
pub struct RotationRequest<'a> {
    pub device_id: i64,
    /// Restore epoch the approval saw. A restore since then rejects staging.
    pub restore_epoch: i64,
    /// Login probes the firmware tolerates. Zero allows no automatic probe.
    pub probe_budget: i64,
    pub actor: &'a str,
}

/// Fence for later transitions of one staged rotation.
#[derive(Clone, Debug, Eq, PartialEq, sqlx::FromRow)]
pub struct RotationFence {
    pub id: i64,
    pub device_id: i64,
    pub secret_id: String,
    pub old_secret_version: i64,
    pub new_secret_version: i64,
    pub restore_epoch: i64,
}

#[derive(Deserialize)]
struct Login {
    username: Zeroizing<String>,
}

#[derive(Serialize)]
struct Credentials<'a> {
    username: &'a str,
    password: &'a str,
}

#[derive(Clone, PartialEq, sqlx::FromRow)]
struct Identity {
    vendor: String,
    secret_id: String,
    secret_version: i64,
    pinned_fingerprint: Vec<u8>,
    model: String,
    role: String,
    verified_serial: String,
    firmware_version: String,
}

/// A KDF version committed before derivation. It is never reused.
struct Allocation {
    identity: Identity,
    profile: PasswordProfile,
    seed_id: String,
    new_version: i64,
}

impl SecretStore {
    /// Stage NEW before any device write. Keep the device on verified OLD.
    ///
    /// First commit the next KDF version, then derive, then stage NEW and the
    /// rotation row in one transaction. A failure after the first commit burns
    /// the version and stages nothing.
    ///
    /// # Errors
    ///
    /// Returns an error if the model has no proven password profile, recovery is
    /// unverified, the device is unverified or already rotating, the restore epoch
    /// moved, or SQLite cannot commit.
    pub async fn stage_password_rotation(
        &self,
        request: &RotationRequest<'_>,
    ) -> Result<RotationFence, RotationError> {
        if request.probe_budget < 0 {
            return Err(RotationError::BudgetExhausted);
        }
        let allocation = self.allocate_password_version(request).await?;
        let source = self.local_seed(&allocation.seed_id).await?;
        let password = source
            .derive(
                &allocation.identity.verified_serial,
                ADMIN_PURPOSE,
                allocation.new_version,
            )
            .await?;
        if !allocation.profile.accepts(password.expose()) {
            return Err(PasswordError::UnsupportedProfile.into());
        }
        self.stage_allocated(request, &allocation, &password).await
    }

    async fn allocate_password_version(
        &self,
        request: &RotationRequest<'_>,
    ) -> Result<Allocation, RotationError> {
        let _write = self.writes.lock().await;
        let mut tx = self.database.begin_with("BEGIN IMMEDIATE").await?;
        let identity = admissible_identity(&mut tx, request).await?;
        let profile = rotation_profile(&identity).ok_or(PasswordError::UnsupportedProfile)?;
        let seed_id = self.seed_id_in(&mut tx).await?;
        let new_version: i64 = sqlx::query_scalar(
            "INSERT INTO password_kdf_versions (seed_id, slot, purpose, last_version)
             VALUES (?, ?, ?, 1)
             ON CONFLICT DO UPDATE SET last_version = last_version + 1
             RETURNING last_version",
        )
        .bind(&seed_id)
        .bind(&identity.verified_serial)
        .bind(ADMIN_PURPOSE)
        .fetch_one(&mut *tx)
        .await?;
        tx.commit().await?;
        Ok(Allocation {
            identity,
            profile,
            seed_id,
            new_version,
        })
    }

    async fn stage_allocated(
        &self,
        request: &RotationRequest<'_>,
        allocation: &Allocation,
        password: &DevicePassword,
    ) -> Result<RotationFence, RotationError> {
        let _write = self.writes.lock().await;
        let mut tx = self.database.begin_with("BEGIN IMMEDIATE").await?;
        if admissible_identity(&mut tx, request).await? != allocation.identity {
            return Err(RotationError::Stale);
        }
        let identity = &allocation.identity;
        let login = self
            .read_verified_in(&mut tx, &identity.secret_id, identity.secret_version)
            .await?;
        let login: Login =
            serde_json::from_slice(&login).map_err(|_| StoreError::Authentication)?;
        let mut value = Zeroizing::new(Vec::with_capacity(
            login.username.len() + password.expose().len() + 64,
        ));
        serde_json::to_writer(
            &mut *value,
            &Credentials {
                username: &login.username,
                password: password.expose(),
            },
        )
        .map_err(|_| StoreError::Authentication)?;
        let new_secret_version = self
            .stage_secret_in(&mut tx, &identity.secret_id, &value)
            .await?;
        // OLD has a KDF version only if the last rotation from this seed is still in place.
        let fence: RotationFence = sqlx::query_as(
            "INSERT INTO password_rotations
                (device_id, secret_id, old_secret_version, new_secret_version, source, seed_id,
                 slot, purpose, old_version, new_version, state, pinned_fingerprint,
                 expected_model, expected_role, expected_serial, expected_firmware,
                 restore_epoch, probe_budget, created_by)
             VALUES (?1, ?2, ?3, ?4, 'local', ?5, ?6, ?7,
                 (SELECT new_version FROM password_rotations
                  WHERE device_id = ?1 AND seed_id = ?5 AND slot = ?6 AND purpose = ?7
                    AND state = 'succeeded' AND new_secret_version = ?3
                  ORDER BY id DESC LIMIT 1),
                 ?8, 'staged', ?9, ?10, ?11, ?6, ?12, ?13, ?14, ?15)
             RETURNING id, device_id, secret_id, old_secret_version, new_secret_version,
                       restore_epoch",
        )
        .bind(request.device_id)
        .bind(&identity.secret_id)
        .bind(identity.secret_version)
        .bind(new_secret_version)
        .bind(&allocation.seed_id)
        .bind(&identity.verified_serial)
        .bind(ADMIN_PURPOSE)
        .bind(allocation.new_version)
        .bind(&identity.pinned_fingerprint)
        .bind(&identity.model)
        .bind(&identity.role)
        .bind(&identity.firmware_version)
        .bind(request.restore_epoch)
        .bind(request.probe_budget)
        .bind(request.actor)
        .fetch_one(&mut *tx)
        .await?;
        // Fence out poll results read before the quarantine started.
        sqlx::query("UPDATE devices SET poll_revision = poll_revision + 1 WHERE id = ?")
            .bind(request.device_id)
            .execute(&mut *tx)
            .await?;
        audit(&mut tx, request.actor, "password_rotation.staged", &fence).await?;
        tx.commit().await?;
        Ok(fence)
    }

    /// Return the seed ID for the admin purpose. Create and verify a new seed if none exists.
    async fn seed_id_in(&self, tx: &mut Transaction<'_, Sqlite>) -> Result<String, RotationError> {
        if let Some(seed_id) =
            sqlx::query_scalar("SELECT seed_id FROM password_kdf_seeds WHERE purpose = ?")
                .bind(ADMIN_PURPOSE)
                .fetch_optional(&mut **tx)
                .await?
        {
            return Ok(seed_id);
        }
        let seed_id = format!(
            "local-{}",
            crate::auth::request_id().map_err(|_| PasswordError::Random)?
        );
        let seed = new_seed()?;
        let secret_id = seed_secret_id(&seed_id);
        let version = self.stage_secret_in(tx, &secret_id, &seed).await?;
        self.verify_secret_in(tx, &secret_id, version).await?;
        sqlx::query("INSERT INTO password_kdf_seeds (purpose, seed_id) VALUES (?, ?)")
            .bind(ADMIN_PURPOSE)
            .bind(&seed_id)
            .execute(&mut **tx)
            .await?;
        Ok(seed_id)
    }

    async fn local_seed(&self, seed_id: &str) -> Result<LocalSeed, RotationError> {
        let mut tx = self.database.begin().await?;
        let version: i64 = sqlx::query_scalar(
            "SELECT version FROM secret_versions WHERE secret_id = ? AND state = 'verified'",
        )
        .bind(seed_secret_id(seed_id))
        .fetch_optional(&mut *tx)
        .await?
        .ok_or(StoreError::Unavailable)?;
        let seed = self
            .read_verified_in(&mut tx, &seed_secret_id(seed_id), version)
            .await?;
        tx.commit().await?;
        Ok(LocalSeed { seed })
    }

    /// Record dispatch before the device write. Commit this before any send.
    ///
    /// # Errors
    ///
    /// Returns an error if the fence is stale or SQLite cannot commit.
    pub async fn mark_password_dispatched(
        &self,
        fence: &RotationFence,
        actor: &str,
    ) -> Result<(), RotationError> {
        let _write = self.writes.lock().await;
        let mut tx = self.database.begin_with("BEGIN IMMEDIATE").await?;
        check_fence(&mut tx, fence, "state = 'staged'").await?;
        set_state(&mut tx, fence.id, "dispatched").await?;
        audit(&mut tx, actor, "password_rotation.dispatched", fence).await?;
        tx.commit().await?;
        Ok(())
    }

    /// Reserve one login probe before it starts. An interrupted probe still counts.
    ///
    /// # Errors
    ///
    /// Returns an error if the budget is used up, the cooldown is active, the fence
    /// is stale, or SQLite cannot commit.
    pub async fn reserve_probe_attempt(
        &self,
        fence: &RotationFence,
        cooldown_secs: i64,
    ) -> Result<i64, RotationError> {
        let _write = self.writes.lock().await;
        let mut tx = self.database.begin_with("BEGIN IMMEDIATE").await?;
        check_fence(&mut tx, fence, DISPATCHED).await?;
        let (used, budget, waiting): (i64, i64, bool) = sqlx::query_as(
            "SELECT probe_attempts_used, probe_budget, next_probe_at > unixepoch()
             FROM password_rotations WHERE id = ?",
        )
        .bind(fence.id)
        .fetch_one(&mut *tx)
        .await?;
        if used >= budget {
            return Err(RotationError::BudgetExhausted);
        }
        if waiting {
            return Err(RotationError::Cooldown);
        }
        sqlx::query(
            "UPDATE password_rotations SET probe_attempts_used = probe_attempts_used + 1,
                 next_probe_at = unixepoch() + max(?, 0), updated_at = unixepoch()
             WHERE id = ?",
        )
        .bind(cooldown_secs)
        .bind(fence.id)
        .execute(&mut *tx)
        .await?;
        tx.commit().await?;
        Ok(used + 1)
    }

    /// Commit proven NEW: verify it, retire OLD, move the device pointer.
    /// Call only after the caller holds two fresh authenticated NEW reads.
    ///
    /// # Errors
    ///
    /// Returns an error if the device pointer, restore epoch, versions or state
    /// changed. Nothing persists on error, including the audit event.
    pub async fn commit_password_cutover(
        &self,
        fence: &RotationFence,
        actor: &str,
    ) -> Result<(), RotationError> {
        let _write = self.writes.lock().await;
        let mut tx = self.database.begin_with("BEGIN IMMEDIATE").await?;
        check_fence(&mut tx, fence, DISPATCHED).await?;
        self.verify_secret_in(&mut tx, &fence.secret_id, fence.new_secret_version)
            .await
            .map_err(|_| RotationError::Stale)?;
        // Resolve first: the quarantine trigger blocks pointer moves while unresolved.
        set_state(&mut tx, fence.id, "succeeded").await?;
        let moved = sqlx::query(
            "UPDATE devices SET secret_version = ?, poll_revision = poll_revision + 1
             WHERE id = ? AND secret_id = ? AND secret_version = ?",
        )
        .bind(fence.new_secret_version)
        .bind(fence.device_id)
        .bind(&fence.secret_id)
        .bind(fence.old_secret_version)
        .execute(&mut *tx)
        .await?;
        if moved.rows_affected() != 1 {
            return Err(RotationError::Stale);
        }
        audit(&mut tx, actor, "password_rotation.succeeded", fence).await?;
        tx.commit().await?;
        Ok(())
    }

    /// Commit proof that NEW never took effect: retire NEW and keep OLD.
    ///
    /// # Errors
    ///
    /// Returns an error if the device pointer, restore epoch, versions or state
    /// changed. Nothing persists on error, including the audit event.
    pub async fn commit_password_no_effect(
        &self,
        fence: &RotationFence,
        actor: &str,
    ) -> Result<(), RotationError> {
        let _write = self.writes.lock().await;
        let mut tx = self.database.begin_with("BEGIN IMMEDIATE").await?;
        check_fence(&mut tx, fence, DISPATCHED).await?;
        let retired = sqlx::query(
            "UPDATE secret_versions SET state = 'retired'
             WHERE secret_id = ? AND version = ? AND state = 'pending'
               AND version = (SELECT max(version) FROM secret_versions WHERE secret_id = ?)",
        )
        .bind(&fence.secret_id)
        .bind(fence.new_secret_version)
        .bind(&fence.secret_id)
        .execute(&mut *tx)
        .await?;
        if retired.rows_affected() != 1 {
            return Err(RotationError::Stale);
        }
        set_state(&mut tx, fence.id, "no_effect").await?;
        audit(&mut tx, actor, "password_rotation.no_effect", fence).await?;
        tx.commit().await?;
        Ok(())
    }

    /// Count rotations that succeeded at or after the last Manager backup export.
    /// A backup at the same second counts as older, so the count never understates.
    ///
    /// # Errors
    ///
    /// Returns an error if SQLite cannot read the count.
    pub(crate) async fn rotated_since_last_backup(&self) -> Result<i64, StoreError> {
        Ok(sqlx::query_scalar(
            "SELECT count(*) FROM password_rotations WHERE state = 'succeeded'
               AND resolved_at >= coalesce(
                   (SELECT max(at) FROM audit_events WHERE action = 'backup.ready'), 0)",
        )
        .fetch_one(&self.database)
        .await?)
    }

    async fn read_verified_in(
        &self,
        tx: &mut Transaction<'_, Sqlite>,
        id: &str,
        version: i64,
    ) -> Result<Zeroizing<Vec<u8>>, StoreError> {
        let (active, keyring) = self.verified_keyring(tx).await?;
        let (generation, token): (i64, String) = sqlx::query_as(
            "SELECT generation, ciphertext FROM secret_versions
             WHERE secret_id = ? AND version = ? AND state = 'verified'",
        )
        .bind(id)
        .bind(version)
        .fetch_optional(&mut **tx)
        .await?
        .ok_or(StoreError::Unavailable)?;
        if generation != active {
            return Err(StoreError::Authentication);
        }
        decrypt_secret(&keyring, id, version, generation, &token)
    }
}

fn seed_secret_id(seed_id: &str) -> String {
    format!("kdf-seed:{seed_id}")
}

fn rotation_profile(identity: &Identity) -> Option<PasswordProfile> {
    #[cfg(test)]
    if identity.model == tests::ROTATION_TEST_MODEL {
        return Some(registry::DERIVED_PASSWORD_PROFILE);
    }
    registry::password_profile(&identity.vendor, &identity.model)
}

/// Load the verified identity of a device that may start a rotation.
async fn admissible_identity(
    conn: &mut SqliteConnection,
    request: &RotationRequest<'_>,
) -> Result<Identity, RotationError> {
    if restore_epoch(conn).await? != request.restore_epoch {
        return Err(RotationError::Stale);
    }
    let identity: Identity = sqlx::query_as(
        "SELECT d.vendor, d.secret_id, d.secret_version, d.pinned_fingerprint, d.model, d.role,
                d.verified_serial, d.firmware_version
         FROM devices d JOIN secret_versions s
           ON s.secret_id = d.secret_id AND s.version = d.secret_version
         WHERE d.id = ? AND s.state = 'verified' AND d.pending_fingerprint IS NULL
           AND length(d.pinned_fingerprint) = 32 AND length(d.verified_serial) > 0
           AND length(d.firmware_version) > 0",
    )
    .bind(request.device_id)
    .fetch_optional(&mut *conn)
    .await?
    .ok_or(RotationError::Unverified)?;
    let open: bool = sqlx::query_scalar(sqlx::AssertSqlSafe(format!(
        "SELECT EXISTS (SELECT 1 FROM password_rotations
         WHERE (device_id = ? OR secret_id = ?) AND {UNRESOLVED})"
    )))
    .bind(request.device_id)
    .bind(&identity.secret_id)
    .fetch_one(conn)
    .await?;
    if open {
        return Err(RotationError::Unresolved);
    }
    Ok(identity)
}

async fn restore_epoch(conn: &mut SqliteConnection) -> sqlx::Result<i64> {
    sqlx::query_scalar("SELECT COALESCE(max(id), 0) FROM recovery_restores")
        .fetch_one(conn)
        .await
}

/// Check the rotation row, device pointer and restore epoch in the open transaction.
async fn check_fence(
    conn: &mut SqliteConnection,
    fence: &RotationFence,
    states: &'static str,
) -> Result<(), RotationError> {
    if restore_epoch(conn).await? != fence.restore_epoch {
        return Err(RotationError::Stale);
    }
    let current: bool = sqlx::query_scalar(sqlx::AssertSqlSafe(format!(
        "SELECT EXISTS (SELECT 1 FROM password_rotations r JOIN devices d ON d.id = r.device_id
         WHERE r.id = ? AND r.device_id = ? AND r.secret_id = ? AND r.old_secret_version = ?
           AND r.new_secret_version = ? AND r.restore_epoch = ? AND r.{states}
           AND d.secret_id = r.secret_id AND d.secret_version = r.old_secret_version)"
    )))
    .bind(fence.id)
    .bind(fence.device_id)
    .bind(&fence.secret_id)
    .bind(fence.old_secret_version)
    .bind(fence.new_secret_version)
    .bind(fence.restore_epoch)
    .fetch_one(conn)
    .await?;
    if current {
        Ok(())
    } else {
        Err(RotationError::Stale)
    }
}

async fn set_state(conn: &mut SqliteConnection, id: i64, state: &str) -> sqlx::Result<()> {
    sqlx::query(
        "UPDATE password_rotations SET state = ?1, updated_at = unixepoch(),
             resolved_at = CASE WHEN ?1 IN ('succeeded', 'no_effect', 'cancelled')
                                THEN unixepoch() END
         WHERE id = ?2",
    )
    .bind(state)
    .bind(id)
    .execute(conn)
    .await?;
    Ok(())
}

/// Record IDs and versions only. Never record a password, hash or seed.
async fn audit(
    conn: &mut SqliteConnection,
    actor: &str,
    action: &str,
    fence: &RotationFence,
) -> Result<(), RotationError> {
    let request_id = crate::auth::request_id().map_err(|_| StoreError::Unavailable)?;
    sqlx::query(
        "INSERT INTO audit_events (actor, request_id, action, target, detail_json)
         VALUES (?, ?, ?, ?, json_object('rotation_id', ?, 'old_secret_version', ?,
                                         'new_secret_version', ?))",
    )
    .bind(actor)
    .bind(request_id)
    .bind(action)
    .bind(fence.device_id.to_string())
    .bind(fence.id)
    .bind(fence.old_secret_version)
    .bind(fence.new_secret_version)
    .execute(conn)
    .await?;
    Ok(())
}

#[cfg(test)]
pub(crate) mod tests;
