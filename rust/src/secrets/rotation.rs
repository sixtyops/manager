//! Durable state for one device password rotation.
//!
//! SAFETY INVARIANT: `devices.secret_version` keeps the verified OLD version until
//! a fenced cutover proves NEW. Only a terminal state releases auth quarantine.

use sqlx::SqliteConnection;

use super::password::PasswordError;
use crate::{
    devices::registry::PasswordProfile,
    recovery::{SecretStore, StoreError},
};

mod local;
mod stage;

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
/// Return the proven password profile for `(vendor, model)`.
pub(crate) type ProfileFor = fn(&str, &str) -> Option<PasswordProfile>;

const UNRESOLVED: &str = "state IN ('staged', 'dispatched', 'recovery_pending')";
const DISPATCHED: &str = "state IN ('dispatched', 'recovery_pending')";

#[derive(Debug, thiserror::Error)]
pub enum RotationError {
    #[error("Restore OpenBao Transit settings or select MANAGER_PASSWORD_SOURCE=local explicitly.")]
    TransitConfigurationMissing,
    #[error(transparent)]
    Password(#[from] PasswordError),
    #[error("Verify the device identity and credential before rotation.")]
    Unverified,
    #[error("Resolve the open password rotation for this device first.")]
    Unresolved,
    #[error("Finish the open firmware update or config write for this device first.")]
    ActiveWrite,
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

impl SecretStore {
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
