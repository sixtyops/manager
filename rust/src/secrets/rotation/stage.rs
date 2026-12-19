//! Stage a password rotation: allocate the KDF version, derive, then stage NEW.

use serde::{Deserialize, Serialize};
use sqlx::{Sqlite, SqliteConnection, Transaction};
use zeroize::Zeroizing;

use super::{
    ADMIN_PURPOSE, ProfileFor, RotationError, RotationFence, RotationRequest, UNRESOLVED, audit,
    local::LocalSeed, restore_epoch,
};
use crate::{
    devices::registry::PasswordProfile,
    recovery::{SecretStore, StoreError},
    secrets::{
        decrypt_secret,
        password::{DevicePassword, PasswordError, PasswordSource, SourceKey, SourceKind},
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
    ip: String,
    pin_transport: String,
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
    source: SourceKind,
    seed_id: String,
    key_version: i64,
    new_version: i64,
}

#[derive(Clone, Copy)]
enum Selection {
    StandaloneDefault,
    Explicit,
}

impl Selection {
    async fn validate(self, conn: &mut SqliteConnection) -> Result<(), RotationError> {
        if matches!(self, Self::StandaloneDefault) {
            let used_transit: bool = sqlx::query_scalar(
                "SELECT EXISTS (SELECT 1 FROM password_kdf_versions WHERE source = 'openbao_transit')
                     OR EXISTS (SELECT 1 FROM password_rotations WHERE source = 'openbao_transit')",
            )
            .fetch_one(conn)
            .await?;
            if used_transit {
                return Err(RotationError::TransitConfigurationMissing);
            }
        }
        Ok(())
    }
}

impl SecretStore {
    pub(crate) async fn stage_explicit_local(
        &self,
        request: &RotationRequest<'_>,
        profile_for: ProfileFor,
    ) -> Result<RotationFence, RotationError> {
        self.stage_with_source(request, profile_for, &LocalSeed { store: self })
            .await
    }

    /// Use the standalone default only while there is no Transit history.
    pub(crate) async fn stage_with_profile(
        &self,
        request: &RotationRequest<'_>,
        profile_for: ProfileFor,
    ) -> Result<RotationFence, RotationError> {
        self.stage_selected(
            request,
            profile_for,
            &LocalSeed { store: self },
            Selection::StandaloneDefault,
        )
        .await
    }

    /// Derive through the selected source after committing its allocation.
    pub(crate) async fn stage_with_source(
        &self,
        request: &RotationRequest<'_>,
        profile_for: ProfileFor,
        source: &impl PasswordSource,
    ) -> Result<RotationFence, RotationError> {
        self.stage_selected(request, profile_for, source, Selection::Explicit)
            .await
    }

    async fn stage_selected(
        &self,
        request: &RotationRequest<'_>,
        profile_for: ProfileFor,
        source: &impl PasswordSource,
        selection: Selection,
    ) -> Result<RotationFence, RotationError> {
        if request.probe_budget < 0 {
            return Err(RotationError::BudgetExhausted);
        }
        let allocation = self
            .allocate_password_version(request, profile_for, source.key(), selection)
            .await?;
        let password = source
            .derive(
                &allocation.seed_id,
                allocation.key_version,
                &allocation.identity.verified_serial,
                ADMIN_PURPOSE,
                allocation.new_version,
            )
            .await?;
        if !allocation.profile.accepts(password.expose()) {
            return Err(PasswordError::UnsupportedProfile.into());
        }
        self.stage_allocated(request, &allocation, &password, selection)
            .await
    }

    async fn allocate_password_version(
        &self,
        request: &RotationRequest<'_>,
        profile_for: ProfileFor,
        key: SourceKey<'_>,
        selection: Selection,
    ) -> Result<Allocation, RotationError> {
        let _write = self.writes.lock().await;
        let mut tx = self.database.begin_with("BEGIN IMMEDIATE").await?;
        selection.validate(&mut tx).await?;
        let identity = admissible_identity(&mut tx, request).await?;
        let profile = profile_for(&identity.vendor, &identity.model)
            .ok_or(PasswordError::UnsupportedProfile)?;
        self.verified_keyring(&mut tx).await?;
        let seed_id = match key.seed_id {
            None if key.kind == SourceKind::Local && key.key_version == 1 => {
                self.seed_id_in(&mut tx).await?
            }
            Some(id) if key.kind == SourceKind::OpenBaoTransit => id.to_owned(),
            _ => return Err(PasswordError::InvalidInput.into()),
        };
        let new_version: i64 = sqlx::query_scalar(
            "INSERT INTO password_kdf_versions (source, seed_id, key_version, slot, purpose, last_version)
             SELECT ?1, ?2, ?3, ?4, ?5, coalesce(max(last_version), 0) + 1
             FROM password_kdf_versions
             WHERE source = ?1 AND seed_id = ?2 AND slot = ?4 AND purpose = ?5
             ON CONFLICT DO UPDATE SET last_version = excluded.last_version
             RETURNING last_version",
        )
        .bind(key.kind.as_str())
        .bind(&seed_id)
        .bind(key.key_version)
        .bind(&identity.verified_serial)
        .bind(ADMIN_PURPOSE)
        .fetch_one(&mut *tx)
        .await?;
        tx.commit().await?;
        Ok(Allocation {
            identity,
            profile,
            source: key.kind,
            seed_id,
            key_version: key.key_version,
            new_version,
        })
    }

    async fn stage_allocated(
        &self,
        request: &RotationRequest<'_>,
        allocation: &Allocation,
        password: &DevicePassword,
        selection: Selection,
    ) -> Result<RotationFence, RotationError> {
        let _write = self.writes.lock().await;
        let mut tx = self.database.begin_with("BEGIN IMMEDIATE").await?;
        selection.validate(&mut tx).await?;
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
                 key_version, slot, purpose, old_version, new_version, state, pinned_fingerprint,
                 expected_model, expected_role, expected_serial, expected_firmware,
                 restore_epoch, probe_budget, created_by)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9,
                 (SELECT new_version FROM password_rotations
                  WHERE device_id = ?1 AND source = ?5 AND seed_id = ?6 AND key_version = ?7
                    AND slot = ?8 AND purpose = ?9
                    AND state = 'succeeded' AND new_secret_version = ?3
                  ORDER BY id DESC LIMIT 1),
                 ?10, 'staged', ?11, ?12, ?13, ?8, ?14, ?15, ?16, ?17)
             RETURNING id, device_id, secret_id, old_secret_version, new_secret_version,
                       restore_epoch",
        )
        .bind(request.device_id)
        .bind(&identity.secret_id)
        .bind(identity.secret_version)
        .bind(new_secret_version)
        .bind(allocation.source.as_str())
        .bind(&allocation.seed_id)
        .bind(allocation.key_version)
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

/// Load the verified identity of a device that may start a rotation.
async fn admissible_identity(
    conn: &mut SqliteConnection,
    request: &RotationRequest<'_>,
) -> Result<Identity, RotationError> {
    if restore_epoch(conn).await? != request.restore_epoch {
        return Err(RotationError::Stale);
    }
    let identity: Identity = sqlx::query_as(
        "SELECT d.vendor, d.ip, d.pin_transport, d.secret_id, d.secret_version, d.pinned_fingerprint, d.model, d.role,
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
