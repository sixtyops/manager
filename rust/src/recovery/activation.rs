use serde::Serialize;
use sqlx::{Connection, SqliteConnection};
use zeroize::Zeroizing;

use crate::{
    auth::Admin,
    queue::backup::{retry_cutoff, retry_latest},
};

use super::{
    RecoveryRow, SecretStore, StoreError, files, recovery_row,
    restore::{RestoreError, attach, has_backup_jobs, validate},
    unwrap_keyring,
};

#[derive(sqlx::FromRow, Serialize)]
pub(super) struct Restored {
    operation_id: i64,
    backup_id: i64,
    generation: i64,
}

impl SecretStore {
    pub(super) async fn last_restore(&self) -> Result<Option<Restored>, StoreError> {
        Ok(sqlx::query_as(
            "SELECT operation_id, backup_id, generation FROM recovery_restores
             ORDER BY id DESC LIMIT 1",
        )
        .fetch_optional(&self.database)
        .await?)
    }

    pub(super) async fn record_restore_rejection(
        &self,
        admin: &Admin,
        backup_id: i64,
    ) -> Result<(), StoreError> {
        let mut tx = self.database.begin_with("BEGIN IMMEDIATE").await?;
        admin
            .record(&mut tx, "recovery.restore_rejected", backup_id)
            .await?;
        tx.commit().await?;
        Ok(())
    }

    pub(super) async fn activate(
        &self,
        backup_id: i64,
        operation_id: i64,
        key: Option<Zeroizing<String>>,
        admin: &Admin,
    ) -> Result<Restored, RestoreError> {
        if backup_id <= 0 || operation_id <= 0 {
            return Err(StoreError::InvalidOperation.into());
        }
        let _write = self.writes.lock().await;
        let key = key
            .filter(|key| !key.is_empty())
            .ok_or(RestoreError::MissingKey)?;
        if let Some(result) = sqlx::query_as::<_, Restored>(
            "SELECT operation_id, backup_id, generation FROM recovery_restores
             WHERE operation_id = ?",
        )
        .bind(operation_id)
        .fetch_optional(&self.database)
        .await?
        {
            if result.backup_id != backup_id {
                return Err(RestoreError::OperationConflict);
            }
            let row = recovery_row(&mut *self.database.acquire().await?)
                .await?
                .ok_or(RestoreError::InvalidBackup)?;
            unwrap_keyring(&row, &key).map_err(|_| RestoreError::InvalidBackup)?;
            return Ok(result);
        }
        let (path, _upload) = self.backup_path(backup_id).await?;
        let now = jiff::Timestamp::now().as_millisecond();
        let row = validate(&path, &key, now).await?;
        let result = Restored {
            operation_id,
            backup_id,
            generation: row.generation,
        };

        // Let readers load their key before SQLite can select a new slot.
        let _slots = self.slot_readers.write().await;
        let mut conn = self.database.acquire().await?;
        conn.close_on_drop();
        sqlx::query("PRAGMA trusted_schema = OFF")
            .execute(&mut *conn)
            .await?;
        attach(&mut conn, &path).await?;
        let replaced = self.replace(&mut conn, row, key, &result, admin, now).await;
        if let Err(error) = conn.close().await {
            tracing::error!(%error, "recovery.connection_close_failed");
        }
        if let Err(error) = self.reconcile_slots().await {
            tracing::error!(%error, "recovery.slot_cleanup_failed");
        }
        replaced?;
        Ok(result)
    }

    async fn replace(
        &self,
        conn: &mut SqliteConnection,
        row: RecoveryRow,
        key: Zeroizing<String>,
        result: &Restored,
        admin: &Admin,
        now: i64,
    ) -> Result<(), RestoreError> {
        let mut tx = conn.begin_with("BEGIN IMMEDIATE").await?;
        if password_rotation_blocks_restore(&mut tx).await?
            || !crate::executor::prepare_restore(&mut tx).await?
        {
            return Err(RestoreError::ActiveAttempt);
        }
        replace_rows(&mut tx, now).await?;
        sqlx::query(
            "INSERT INTO recovery_restores (operation_id, backup_id, generation) VALUES (?, ?, ?)",
        )
        .bind(result.operation_id)
        .bind(result.backup_id)
        .bind(result.generation)
        .execute(&mut *tx)
        .await?;
        let slot = files::write_slot(self.key_dir.clone(), key).await?;
        #[cfg(test)]
        tests::checkpoint("slot");

        sqlx::query("INSERT OR REPLACE INTO recovery_keyring VALUES (1, 1, ?, ?, ?, 1)")
            .bind(slot)
            .bind(row.generation)
            .bind(row.wrapped_keyring)
            .execute(&mut *tx)
            .await?;
        admin
            .record(&mut tx, "recovery.restore_completed", result.backup_id)
            .await?;
        tx.commit().await?;
        #[cfg(test)]
        tests::checkpoint("commit");
        Ok(())
    }
}

/// Refuse a restore that would drop a password candidate: an unresolved rotation
/// in the live database or the backup, or a live cutover whose NEW the backup lacks.
async fn password_rotation_blocks_restore(
    conn: &mut SqliteConnection,
) -> Result<bool, sqlx::Error> {
    if sqlx::query_scalar(
        "SELECT EXISTS (SELECT 1 FROM main.password_rotations
         WHERE state IN ('staged', 'dispatched', 'recovery_pending'))",
    )
    .fetch_one(&mut *conn)
    .await?
    {
        return Ok(true);
    }
    let in_backup: bool = sqlx::query_scalar(
        "SELECT EXISTS (SELECT 1 FROM backup.sqlite_schema
         WHERE type = 'table' AND name = 'password_rotations')",
    )
    .fetch_one(&mut *conn)
    .await?;
    if in_backup
        && sqlx::query_scalar(
            "SELECT EXISTS (SELECT 1 FROM backup.password_rotations
             WHERE state IN ('staged', 'dispatched', 'recovery_pending'))",
        )
        .fetch_one(&mut *conn)
        .await?
    {
        return Ok(true);
    }
    // Devices hold NEW after a cutover. A backup without NEW would lock Manager out.
    sqlx::query_scalar(
        "SELECT EXISTS (SELECT 1 FROM main.password_rotations r WHERE r.state = 'succeeded'
             AND NOT EXISTS (SELECT 1 FROM backup.secret_versions b
                             WHERE b.secret_id = r.secret_id AND b.version = r.new_secret_version))",
    )
    .fetch_one(conn)
    .await
}

/// Keep rotation tuples and the seed that derived them. Keep the larger KDF
/// counter so a restore never reuses a version. Restore refuses unresolved rows.
async fn restore_password_rotations(
    conn: &mut SqliteConnection,
    version: i64,
) -> Result<(), sqlx::Error> {
    let (source, key_version) = if version >= 51 {
        ("source", "key_version")
    } else {
        ("'local'", "1")
    };
    sqlx::raw_sql(sqlx::AssertSqlSafe(format!(
        "INSERT INTO main.password_kdf_seeds (purpose, seed_id)
             SELECT purpose, seed_id FROM backup.password_kdf_seeds;
         INSERT INTO main.password_kdf_versions (source, seed_id, key_version, slot, purpose, last_version)
             SELECT {source}, seed_id, {key_version}, slot, purpose, last_version FROM backup.password_kdf_versions
             WHERE true
             ON CONFLICT DO UPDATE SET last_version = max(last_version, excluded.last_version);
         INSERT INTO main.password_rotations
             (id, device_id, secret_id, old_secret_version, new_secret_version, source, seed_id,
              key_version, slot, purpose, old_version, new_version, state, pinned_fingerprint, expected_model,
              expected_role, expected_serial, expected_firmware, restore_epoch,
              probe_attempts_used, probe_budget, next_probe_at, created_by, created_at,
              updated_at, resolved_at)
             SELECT id, device_id, secret_id, old_secret_version, new_secret_version, source,
                 seed_id, {key_version}, slot, purpose, old_version, new_version, state, pinned_fingerprint,
                 expected_model, expected_role, expected_serial, expected_firmware,
                 restore_epoch, probe_attempts_used, probe_budget, next_probe_at, created_by,
                 created_at, updated_at, resolved_at
             FROM backup.password_rotations;",
    )))
    .execute(conn)
    .await?;
    Ok(())
}

async fn restore_device_fields(
    conn: &mut SqliteConnection,
    version: i64,
) -> Result<(), sqlx::Error> {
    restore_pending_trust(conn, version).await?;
    if version >= 35 {
        copy_observed_snmp_location(conn).await?;
    }
    if version >= 45 {
        sqlx::query(
            "UPDATE main.devices AS d SET hostname = b.hostname
             FROM backup.devices AS b WHERE b.id = d.id",
        )
        .execute(&mut *conn)
        .await?;
    }
    if version >= 47 {
        sqlx::raw_sql(
            "UPDATE main.devices AS d SET firmware_snooze_until = b.firmware_snooze_until,
                 firmware_snooze_reason = b.firmware_snooze_reason
             FROM backup.devices AS b WHERE b.id = d.id;
             UPDATE main.sites AS s SET firmware_snooze_until = b.firmware_snooze_until,
                 firmware_snooze_reason = b.firmware_snooze_reason
             FROM backup.sites AS b WHERE b.id = s.id;",
        )
        .execute(&mut *conn)
        .await?;
    }
    Ok(())
}

async fn replace_rows(conn: &mut SqliteConnection, now: i64) -> Result<(), sqlx::Error> {
    // Keep live Stop and failure holds. Keep the failed jobs that the holds reference.
    // Clear replay keys because restored users can reuse the same numeric IDs.
    sqlx::raw_sql(
        "DELETE FROM main.queue_site_leases;
         DELETE FROM main.config_job_admission
             WHERE job_id NOT IN (SELECT job_id FROM main.config_failure_holds);
         UPDATE main.config_job_admission
             SET key_digest = NULL, intent_json = json_remove(intent_json, '$.v', '$.approved_revision');
         DELETE FROM main.queue_jobs
             WHERE id NOT IN (SELECT job_id FROM main.config_failure_holds);
         DELETE FROM main.sessions;
         DELETE FROM main.armed_grant_dispatch_bindings;
         DELETE FROM main.armed_grants;
         DELETE FROM main.arming_challenges;
         DELETE FROM main.hardware_keys;
         DELETE FROM main.firmware_pending_uploads;
         DELETE FROM main.firmware_approvals;
         DELETE FROM main.firmware_releases;
         DELETE FROM main.firmware_family_targets;
         DELETE FROM main.firmware_artifacts;
         DELETE FROM main.standard_assignments;
         DELETE FROM main.ap_group_memberships;
         DELETE FROM main.ap_groups;
         DELETE FROM main.password_rotations;
         DELETE FROM main.password_kdf_seeds;
         DELETE FROM main.devices;
         DELETE FROM main.sites;
         DELETE FROM main.users;
         DELETE FROM main.settings WHERE key <> 'audit_syslog_last_sent_id';
         DELETE FROM main.secret_versions;
         DELETE FROM main.recovery_rotations;
         INSERT INTO main.settings (key, value) SELECT key, value FROM backup.settings
             WHERE key NOT IN ('firmware.last_checked_at', 'firmware.sync_failure_started_at',
                               'firmware.sync_stale_alerted_at', 'arming.require_hardware_key',
                               'audit_syslog_last_sent_id');
         INSERT INTO main.users (id, username, password_hash, role, enabled)
             SELECT id, username, password_hash, role, enabled FROM backup.users;
         INSERT INTO main.secret_versions (secret_id, version, state, generation, ciphertext)
             SELECT secret_id, version, state, generation, ciphertext FROM backup.secret_versions;",
    )
    .execute(&mut *conn)
    .await?;

    let version: i64 = sqlx::query_scalar("SELECT max(version) FROM backup._sqlx_migrations")
        .fetch_one(&mut *conn)
        .await?;
    if version >= 5 {
        sqlx::raw_sql(
            "INSERT INTO main.sites (id, name, location, latitude, longitude)
                 SELECT id, name, location, latitude, longitude FROM backup.sites;
             INSERT INTO main.devices
                 (id, ip, site_id, vendor, model, role, parent_device_id, secret_id, secret_version)
                 SELECT id, ip, site_id, vendor, model, role, parent_device_id, secret_id, secret_version
                 FROM backup.devices;",
        ).execute(&mut *conn).await?;
    }
    restore_targets(conn, version).await?;
    restore_device_fields(conn, version).await?;
    if version >= 50 {
        restore_password_rotations(conn, version).await?;
    }
    crate::snapshots::restore_history(conn, version).await?;
    restore_backup_results(conn, now).await?;
    if version >= 13 {
        sqlx::raw_sql(
            "INSERT INTO main.ap_groups (id, name, revision)
                 SELECT id, name, revision FROM backup.ap_groups;
             INSERT INTO main.ap_group_memberships (ap_id, group_id)
                 SELECT ap_id, group_id FROM backup.ap_group_memberships;",
        )
        .execute(&mut *conn)
        .await?;
    }
    if version >= 8 {
        sqlx::query(
            "INSERT INTO main.standard_assignments
                 (id, scope_level, scope_id, field, value_json, secret_id, secret_version, revision, actor, at)
                 SELECT id, scope_level, scope_id, field, value_json, secret_id, secret_version, revision, actor, at
                 FROM backup.standard_assignments",
        ).execute(&mut *conn).await?;
    }
    if version >= 16 {
        sqlx::query(
            "INSERT INTO main.firmware_artifacts (id, sha256, filename, size)
                 SELECT id, sha256, filename, size FROM backup.firmware_artifacts",
        )
        .execute(&mut *conn)
        .await?;
    }
    Ok(())
}

async fn restore_targets(conn: &mut SqliteConnection, version: i64) -> Result<(), sqlx::Error> {
    let sql = if version >= 46 {
        let targets = if version >= 49 {
            // Restored releases are not trusted. Fetch and verify each pending image again.
            "INSERT INTO main.firmware_family_targets
                (vendor,family,pin,allow_downgrade,min_days_between_updates,security_override,
                 pending_version,pending_checksum,pending_state,pending_generation)
             SELECT vendor,family,pin,allow_downgrade,min_days_between_updates,security_override,
                 pending_version,pending_checksum,
                 CASE WHEN pending_version IS NOT NULL THEN 'downloading' END,pending_generation+1
             FROM backup.firmware_family_targets;"
        } else {
            "INSERT INTO main.firmware_family_targets
                (vendor,family,pin,allow_downgrade,min_days_between_updates,security_override)
             SELECT vendor,family,pin,allow_downgrade,min_days_between_updates,security_override
             FROM backup.firmware_family_targets;"
        };
        sqlx::raw_sql(targets).execute(&mut *conn).await?;
        "INSERT INTO main.restored_firmware_successes (device_id, last_success_at)
         SELECT a.device_id, max(a.updated_at)
         FROM backup.firmware_attempts a JOIN main.devices d ON d.id = a.device_id
         WHERE a.state = 'succeeded'
         GROUP BY a.device_id;"
    } else {
        "WITH pins AS (
             SELECT substr(key, length('firmware.target.') + 1) AS name, value
             FROM main.settings WHERE key GLOB 'firmware.target.*.*'
         )
         INSERT INTO main.firmware_family_targets(vendor, family, pin, allow_downgrade)
         SELECT substr(name, 1, instr(name, '.') - 1), substr(name, instr(name, '.') + 1),
                json_extract(value, '$[0]'), json_extract(value, '$[1]')
         FROM pins;
         DELETE FROM main.settings WHERE key GLOB 'firmware.target.*.*';"
    };
    sqlx::raw_sql(sql).execute(&mut *conn).await?;
    if version >= 48 {
        sqlx::query(
            "INSERT INTO main.restored_firmware_successes (device_id, last_success_at)
             SELECT s.device_id, s.last_success_at
             FROM backup.restored_firmware_successes s JOIN main.devices d ON d.id = s.device_id
             WHERE true
             ON CONFLICT(device_id) DO UPDATE
             SET last_success_at = max(last_success_at, excluded.last_success_at)",
        )
        .execute(conn)
        .await?;
    }
    Ok(())
}

async fn restore_pending_trust(
    conn: &mut SqliteConnection,
    version: i64,
) -> Result<(), sqlx::Error> {
    if version >= 19 {
        sqlx::query(
            "UPDATE main.devices AS d SET verified_serial = b.verified_serial,
                 pending_fingerprint = coalesce(b.pending_fingerprint, b.pinned_fingerprint)
             FROM backup.devices AS b WHERE b.id = d.id",
        )
        .execute(&mut *conn)
        .await?;
    } else if version >= 11 {
        sqlx::query(
            "UPDATE main.devices AS d SET pending_fingerprint = b.pending_fingerprint
             FROM backup.devices AS b WHERE b.id = d.id",
        )
        .execute(&mut *conn)
        .await?;
    }
    if version >= 37 {
        sqlx::query(
            "UPDATE main.devices AS d SET pin_transport = b.pin_transport
             FROM backup.devices AS b WHERE b.id = d.id",
        )
        .execute(&mut *conn)
        .await?;
    }
    Ok(())
}

async fn copy_observed_snmp_location(conn: &mut SqliteConnection) -> Result<(), sqlx::Error> {
    sqlx::query(
        "UPDATE main.devices AS d SET observed_snmp_location = b.observed_snmp_location
         FROM backup.devices AS b WHERE b.id = d.id",
    )
    .execute(conn)
    .await?;
    Ok(())
}

async fn restore_backup_results(conn: &mut SqliteConnection, now: i64) -> Result<(), sqlx::Error> {
    if has_backup_jobs(conn).await? {
        sqlx::query(
            "INSERT INTO main.queue_jobs (operation_key, site_id, state, created_at, updated_at)
             SELECT q.operation_key, q.site_id, q.state, q.created_at, q.updated_at
             FROM backup.queue_jobs q JOIN backup.queue_backup_jobs b ON b.job_id = q.id
             JOIN main.devices d ON d.id = b.device_id
             WHERE q.state IN ('done', 'failed') AND b.result IS NOT NULL
               AND q.updated_at > ?1 AND q.updated_at <= ?2 AND q.created_at <= ?2",
        )
        .bind(retry_cutoff(now))
        .bind(retry_latest(now))
        .execute(&mut *conn)
        .await?;
        sqlx::query(
            "INSERT INTO main.queue_backup_jobs (job_id, device_id, result)
             SELECT restored.id, b.device_id, b.result
             FROM backup.queue_backup_jobs b JOIN backup.queue_jobs q ON q.id = b.job_id
             JOIN main.queue_jobs restored ON restored.operation_key = q.operation_key
             JOIN main.devices d ON d.id = b.device_id
             WHERE q.state IN ('done', 'failed') AND b.result IS NOT NULL
               AND q.updated_at > ?1 AND q.updated_at <= ?2 AND q.created_at <= ?2",
        )
        .bind(retry_cutoff(now))
        .bind(retry_latest(now))
        .execute(&mut *conn)
        .await?;
    }
    Ok(())
}

#[cfg(test)]
mod tests;
