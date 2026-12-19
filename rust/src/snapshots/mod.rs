//! Storage for scrubbed device configuration versions.

mod backup;
pub(crate) mod backup_api;
mod diff;
pub(crate) mod export;
mod history;
mod retention;
pub(crate) mod scrub;
pub(crate) mod web;

use std::future::poll_fn;

use fernet::{Fernet, MultiFernet};
use serde::Serialize;
use serde_json::{Map, Value};
use sha2::{Digest, Sha256};
use sqlx::{Sqlite, SqliteConnection, Transaction};
use zeroize::Zeroizing;

pub(crate) use crate::devices::registry::extract_standard;
use crate::recovery::{SecretStore, StoreError};

#[doc(hidden)]
pub use crate::bootstrap::serve_with_backup_clock;

/// The export could not be accepted or stored.
#[derive(Debug, thiserror::Error)]
pub enum SnapshotError {
    #[error("Unsupported or incomplete Tachyon config export.")]
    Unsupported,
    #[error(transparent)]
    Store(#[from] StoreError),
    #[error("The config snapshot database operation failed.")]
    Database(#[from] sqlx::Error),
}

/// Metadata from a saved or deduplicated capture.
#[derive(Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Decision {
    pub id: i64,
    pub changed: bool,
    pub config_hash: String,
}

#[derive(sqlx::FromRow)]
struct Row {
    id: i64,
    device_id: i64,
    captured_at: i64,
    schema_version: i64,
    config_hash: String,
    generation: i64,
    ciphertext: String,
}

impl Row {
    fn context(&self) -> String {
        format!(
            "manager.config:{}:{}:{}:{}:{}:",
            self.schema_version, self.device_id, self.id, self.captured_at, self.config_hash
        )
    }

    fn decrypt(&self, generation: i64, keys: &MultiFernet) -> Result<scrub::Payload, StoreError> {
        if self.schema_version != 1 || self.generation != generation {
            return Err(StoreError::Authentication);
        }
        let bytes = self.plaintext(keys)?;
        let payload: scrub::Payload = serde_json::from_slice(
            bytes
                .strip_prefix(self.context().as_bytes())
                .ok_or(StoreError::Authentication)?,
        )
        .map_err(|_| StoreError::Authentication)?;
        if config_hash(&payload.config)? != self.config_hash {
            return Err(StoreError::Authentication);
        }
        Ok(payload)
    }

    fn plaintext(&self, keys: &MultiFernet) -> Result<Zeroizing<Vec<u8>>, StoreError> {
        Ok(Zeroizing::new(
            keys.decrypt(&self.ciphertext)
                .map_err(|_| StoreError::Authentication)?,
        ))
    }
}

fn config_hash(config: &Value) -> Result<String, StoreError> {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let canonical = serde_json::to_vec(config).map_err(|_| StoreError::Authentication)?;
    Ok(Sha256::digest(canonical)
        .into_iter()
        .flat_map(|byte| [HEX[usize::from(byte >> 4)], HEX[usize::from(byte & 15)]])
        .map(char::from)
        .collect())
}

pub(crate) fn native_export(
    vendor: &str,
    bytes: &[u8],
) -> Result<Map<String, Value>, SnapshotError> {
    let vendor = vendor.to_ascii_lowercase();
    let json = serde_json::from_slice::<Value>(bytes);
    let native = match vendor.as_str() {
        "ubiquiti" => match json {
            Ok(Value::Object(native)) => native,
            Ok(_) => return Err(SnapshotError::Unsupported),
            Err(_) => {
                crate::ubiquiti::export::system_cfg(bytes)
                    .map_err(|_| SnapshotError::Unsupported)?
                    .0
            }
        },
        "cambium" => match json
            .ok()
            .and_then(|mut value| value.get_mut("device_props").map(Value::take))
        {
            Some(Value::Object(native)) => native,
            _ => return Err(SnapshotError::Unsupported),
        },
        _ => return Err(SnapshotError::Unsupported),
    };
    Ok(Map::from_iter([
        ("_manager_vendor".into(), Value::String(vendor)),
        ("native".into(), Value::Object(native)),
    ]))
}

impl SecretStore {
    pub(crate) async fn latest_configs_in_tx(
        &self,
        tx: &mut Transaction<'_, Sqlite>,
        device_ids: &[i64],
    ) -> Result<std::collections::BTreeMap<i64, (i64, Value)>, SnapshotError> {
        if device_ids.is_empty() {
            return Ok(std::collections::BTreeMap::new());
        }
        let (generation, keys) = self.verified_keyring(tx).await?;
        let mut configs = std::collections::BTreeMap::new();
        for chunk in device_ids.chunks(500) {
            let mut query = sqlx::QueryBuilder::<Sqlite>::new(
                "SELECT s.id, s.device_id, s.captured_at, s.schema_version, s.config_hash, s.generation, s.ciphertext FROM config_snapshots s JOIN (SELECT device_id, MAX(id) AS id FROM config_snapshots GROUP BY device_id) latest ON latest.id = s.id WHERE s.device_id IN (",
            );
            let mut separated = query.separated(",");
            for id in chunk {
                separated.push_bind(id);
            }
            separated.push_unseparated(")");
            let rows = query.build_query_as::<Row>().fetch_all(&mut **tx).await?;
            for row in rows {
                if let Ok(payload) = row.decrypt(generation, &keys) {
                    configs.insert(row.device_id, (row.captured_at, payload.config));
                }
            }
        }
        Ok(configs)
    }

    /// Save a scrubbed export or return the existing version if it matches the latest.
    /// Normalize native vendor exports with `native_export` before saving.
    ///
    /// Hold the store write lock and use a `BEGIN IMMEDIATE` transaction. Check the
    /// device identity and fence the commit with the lease. Use Unix milliseconds
    /// for the capture time.
    ///
    /// # Errors
    ///
    /// Returns an error for an incomplete export, an unavailable store, or an invalid
    /// snapshot. The caller must roll back on error.
    pub async fn save_config_snapshot(
        &self,
        tx: &mut Transaction<'_, Sqlite>,
        device_id: i64,
        captured_at: i64,
        export: Map<String, Value>,
    ) -> Result<Decision, SnapshotError> {
        let (generation, keys, comparison_key) = self.snapshot_keys(tx).await?;
        let payload = scrub::scrub(export, device_id, &comparison_key)?;
        if let Some(vendor) =
            sqlx::query_scalar::<_, String>("SELECT vendor FROM devices WHERE id = ?")
                .bind(device_id)
                .fetch_optional(&mut **tx)
                .await?
        {
            apply_radio_identity(tx, device_id, &vendor, &payload.config).await?;
        }
        let decision =
            Self::store_payload(tx, device_id, captured_at, &payload, generation, &keys).await?;
        sqlx::query(
            "INSERT INTO config_backup_status (device_id, last_success_at) VALUES (?, ?)
             ON CONFLICT(device_id) DO UPDATE SET last_success_at = max(last_success_at, excluded.last_success_at)",
        )
        .bind(device_id)
        .bind(captured_at)
        .execute(&mut **tx)
        .await?;
        sqlx::query("DELETE FROM config_backup_alerts WHERE device_id = ?")
            .bind(device_id)
            .execute(&mut **tx)
            .await?;
        Ok(decision)
    }

    #[cfg(feature = "bench")]
    pub(crate) async fn save_private_export(
        &self,
        tx: &mut Transaction<'_, Sqlite>,
        id: i64,
        at: i64,
        config: Value,
        original: Zeroizing<String>,
    ) -> Result<Decision, SnapshotError> {
        let (generation, keys) = self.verified_keyring(tx).await?;
        let payload = scrub::Payload {
            config,
            private_export: Some(original),
            tags: std::collections::BTreeMap::new(),
        };
        let decision = SecretStore::store_payload(tx, id, at, &payload, generation, &keys).await?;
        let row: crate::snapshots::Row = sqlx::query_as(
        "SELECT id, device_id, captured_at, schema_version, config_hash, generation, ciphertext FROM config_snapshots WHERE id=? AND device_id=?"
    ).bind(decision.id).bind(id).fetch_one(&mut **tx).await?;
        if row.decrypt(generation, &keys)? != payload {
            return Err(crate::recovery::StoreError::Authentication.into());
        }
        Ok(decision)
    }

    async fn store_payload(
        tx: &mut Transaction<'_, Sqlite>,
        device_id: i64,
        captured_at: i64,
        payload: &scrub::Payload,
        generation: i64,
        keys: &MultiFernet,
    ) -> Result<Decision, SnapshotError> {
        let config_hash = config_hash(&payload.config)?;
        let latest: Option<Row> = sqlx::query_as(
            "SELECT id, device_id, captured_at, schema_version, config_hash, generation, ciphertext
             FROM config_snapshots WHERE device_id = ? ORDER BY id DESC LIMIT 1",
        )
        .bind(device_id)
        .fetch_optional(&mut **tx)
        .await?;
        let mut deduplicated = None;
        if let Some(latest) = latest
            && latest.decrypt(generation, keys)? == *payload
        {
            deduplicated = Some(latest.id);
        }
        let id = if let Some(id) = deduplicated {
            id
        } else {
            let mut row = sqlx::query_as::<_, Row>(
                "INSERT INTO config_snapshots
                 (device_id, captured_at, schema_version, config_hash, generation, ciphertext)
                 VALUES (?, ?, 1, ?, ?, '')
                 RETURNING id, device_id, captured_at, schema_version, config_hash, generation, ciphertext",
            )
            .bind(device_id)
            .bind(captured_at)
            .bind(&config_hash)
            .bind(generation)
            .fetch_one(&mut **tx)
            .await?;
            let mut plaintext = Zeroizing::new(row.context().into_bytes());
            serde_json::to_writer(&mut *plaintext, payload)
                .map_err(|_| StoreError::Authentication)?;
            row.ciphertext = keys.encrypt(&plaintext);
            sqlx::query("UPDATE config_snapshots SET ciphertext = ? WHERE id = ?")
                .bind(row.ciphertext)
                .bind(row.id)
                .execute(&mut **tx)
                .await?;
            row.id
        };
        retention::prune(tx, device_id).await?;
        Ok(Decision {
            id,
            changed: deduplicated.is_none(),
            config_hash,
        })
    }
}

/// Save the hostname and SNMP location and sync an Unassigned device to the
/// site the radio reports. An explicitly assigned site is never overwritten;
/// a differing location surfaces as `snmp_location_mismatch` instead.
pub(crate) async fn apply_radio_identity(
    tx: &mut Transaction<'_, Sqlite>,
    device_id: i64,
    vendor: &str,
    config: &Value,
) -> Result<(), SnapshotError> {
    use crate::bootstrap::inventory::observation::valid_device_text;

    let observed =
        scrub::extract_snmp_location(vendor, config).filter(|value| valid_device_text(value));
    sqlx::query("UPDATE devices SET hostname = ?, observed_snmp_location = ? WHERE id = ?")
        .bind(scrub::hostname(vendor, config).filter(|value| valid_device_text(value)))
        .bind(&observed)
        .bind(device_id)
        .execute(&mut **tx)
        .await?;
    let Some(location) = observed else {
        return Ok(());
    };
    let site: Option<(i64, String)> = sqlx::query_as(
        "SELECT d.site_id, s.name FROM devices d JOIN sites s ON s.id = d.site_id WHERE d.id = ? AND d.parent_device_id IS NULL",
    )
    .bind(device_id)
    .fetch_optional(&mut **tx)
    .await?;
    let Some((site_id, site_name)) = site else {
        return Ok(());
    };
    if !site_name.trim().eq_ignore_ascii_case("Unassigned") {
        return Ok(());
    }
    let target: i64 = match sqlx::query_scalar(
        "SELECT id FROM sites WHERE lower(trim(name)) = lower(trim(?)) ORDER BY id LIMIT 1",
    )
    .bind(&location)
    .fetch_optional(&mut **tx)
    .await?
    {
        Some(id) => id,
        None => {
            sqlx::query_scalar("INSERT INTO sites (name) VALUES (?) RETURNING id")
                .bind(&location)
                .fetch_one(&mut **tx)
                .await?
        }
    };
    sqlx::query("UPDATE devices SET site_id = ? WHERE id = ? AND site_id = ?")
        .bind(target)
        .bind(device_id)
        .bind(site_id)
        .execute(&mut **tx)
        .await?;
    crate::bootstrap::inventory::sync_child_sites(tx, device_id, site_id, target).await?;
    Ok(())
}

pub(crate) async fn rotate(
    conn: &mut SqliteConnection,
    previous_generation: i64,
    previous: &MultiFernet,
    generation: i64,
    next: &Fernet,
) -> Result<(), StoreError> {
    let mut cursor = 0_i64;
    loop {
        let row: Option<Row> = sqlx::query_as(
            "SELECT id, device_id, captured_at, schema_version, config_hash, generation, ciphertext
             FROM config_snapshots WHERE id > ? ORDER BY id LIMIT 1",
        )
        .bind(cursor)
        .fetch_optional(&mut *conn)
        .await?;
        let Some(row) = row else {
            return Ok(());
        };
        row.decrypt(previous_generation, previous)?;
        sqlx::query("UPDATE config_snapshots SET generation = ?, ciphertext = ? WHERE id = ?")
            .bind(generation)
            .bind(next.encrypt(&row.plaintext(previous)?))
            .bind(row.id)
            .execute(&mut *conn)
            .await?;
        cursor = row.id;
    }
}

pub(crate) async fn restore_history(conn: &mut SqliteConnection, version: i64) -> sqlx::Result<()> {
    if version >= 15 {
        sqlx::raw_sql(
            "INSERT INTO main.config_snapshots
                 (id, device_id, captured_at, schema_version, config_hash, generation, ciphertext)
                 SELECT id, device_id, captured_at, schema_version, config_hash, generation, ciphertext
                 FROM backup.config_snapshots;
             INSERT INTO main.config_backup_status (device_id, last_success_at)
                 SELECT device_id, last_success_at FROM backup.config_backup_status;",
        )
        .execute(&mut *conn)
        .await?;
    }
    if version >= 22 {
        sqlx::query(
            "INSERT INTO main.config_backup_alerts (device_id, failures, alerted)
             SELECT device_id, failures, alerted FROM backup.config_backup_alerts",
        )
        .execute(&mut *conn)
        .await?;
    }
    Ok(())
}

pub(crate) async fn validate_backup(
    conn: &mut SqliteConnection,
    generation: i64,
    keys: &MultiFernet,
) -> Result<(), StoreError> {
    let present: bool = sqlx::query_scalar(
        "SELECT EXISTS (SELECT 1 FROM backup.sqlite_schema WHERE name = 'config_snapshots' AND type = 'table')",
    )
    .fetch_one(&mut *conn)
    .await?;
    if present {
        let mut rows = sqlx::query_as::<_, Row>(
            "SELECT id, device_id, captured_at, schema_version, config_hash, generation, ciphertext
             FROM backup.config_snapshots",
        )
        .fetch(conn);
        while let Some(row) = poll_fn(|cx| rows.as_mut().poll_next(cx))
            .await
            .transpose()?
        {
            row.decrypt(generation, keys)?;
        }
    }
    Ok(())
}
