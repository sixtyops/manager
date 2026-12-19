//! Stage a password rotation: allocate the KDF version, derive, then stage NEW.

use serde::{Deserialize, Serialize};
use sqlx::{Sqlite, SqliteConnection, Transaction};
use zeroize::Zeroizing;

use super::{
    ADMIN_PURPOSE, ProfileFor, RotationError, RotationFence, RotationRequest, UNRESOLVED, audit,
    restore_epoch,
};
use crate::{
    devices::registry::{self, PasswordProfile},
    recovery::{SecretStore, StoreError},
    secrets::{
        decrypt_secret,
        password::{DevicePassword, LocalSeed, PasswordError, PasswordSource, new_seed},
    },
};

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
        self.stage_with_profile(request, registry::password_profile)
            .await
    }

    /// Stage with an explicit profile lookup. Production passes the registry.
    pub(crate) async fn stage_with_profile(
        &self,
        request: &RotationRequest<'_>,
        profile_for: ProfileFor,
    ) -> Result<RotationFence, RotationError> {
        if request.probe_budget < 0 {
            return Err(RotationError::BudgetExhausted);
        }
        let allocation = self.allocate_password_version(request, profile_for).await?;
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
        profile_for: ProfileFor,
    ) -> Result<Allocation, RotationError> {
        let _write = self.writes.lock().await;
        let mut tx = self.database.begin_with("BEGIN IMMEDIATE").await?;
        let identity = admissible_identity(&mut tx, request).await?;
        let profile = profile_for(&identity.vendor, &identity.model)
            .ok_or(PasswordError::UnsupportedProfile)?;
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

    pub(super) async fn local_seed(&self, seed_id: &str) -> Result<LocalSeed, RotationError> {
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
    .fetch_one(&mut *conn)
    .await?;
    if open {
        return Err(RotationError::Unresolved);
    }
    // A password write must not race a firmware update or config write on the device.
    let writing: bool = sqlx::query_scalar(concat!(
        "SELECT EXISTS (SELECT 1 FROM firmware_attempts a
                 WHERE a.device_id = ?1 AND a.state NOT IN ('succeeded', 'failed'))
             OR ",
        crate::firmware::leases::pending_firmware_recovery!("?1"),
        " OR EXISTS (SELECT 1 FROM config_write_attempts
                 WHERE outcome IS NULL AND (target_id = ?1 OR ap_id = ?1))"
    ))
    .bind(request.device_id)
    .fetch_one(conn)
    .await?;
    if writing {
        return Err(RotationError::ActiveWrite);
    }
    Ok(identity)
}
