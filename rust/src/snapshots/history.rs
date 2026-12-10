use serde::Serialize;
use serde_json::Value;

use super::{Row, SecretStore, SnapshotError};

#[derive(Serialize, sqlx::FromRow)]
pub(super) struct Metadata {
    id: i64,
    captured_at: i64,
    config_hash: String,
}

impl From<&Row> for Metadata {
    fn from(row: &Row) -> Self {
        Self {
            id: row.id,
            captured_at: row.captured_at,
            config_hash: row.config_hash.clone(),
        }
    }
}

#[derive(Serialize)]
pub(super) struct Snapshot<'a> {
    #[serde(flatten)]
    metadata: Metadata,
    ip: &'a str,
    config_json: Value,
}

impl SecretStore {
    /// Remove snapshots captured before the retention cutoff in Unix milliseconds.
    /// Keep snapshots linked to any configuration write attempt.
    ///
    /// # Errors
    ///
    /// Returns a database error if retention cannot finish.
    pub async fn prune_config_snapshots(
        &self,
        device_id: i64,
        cutoff_ms: i64,
    ) -> Result<u64, SnapshotError> {
        Ok(sqlx::query(
            "DELETE FROM config_snapshots AS s WHERE s.device_id = ? AND s.captured_at < ?
             AND NOT EXISTS (SELECT 1 FROM config_write_attempts WHERE pre_push_id = s.id)
             AND NOT EXISTS (SELECT 1 FROM config_write_attempts WHERE post_push_id = s.id)",
        )
        .bind(device_id)
        .bind(cutoff_ms)
        .execute(&self.database)
        .await?
        .rows_affected())
    }

    pub(super) async fn config_history(
        &self,
        ip: &str,
        limit: u32,
        offset: u32,
    ) -> Result<Vec<Metadata>, SnapshotError> {
        Ok(sqlx::query_as(
            "SELECT s.id, s.captured_at, s.config_hash FROM config_snapshots AS s
             JOIN devices AS d ON d.id = s.device_id WHERE d.ip = ?
             ORDER BY s.id DESC LIMIT ? OFFSET ?",
        )
        .bind(ip)
        .bind(limit)
        .bind(offset)
        .fetch_all(&self.database)
        .await?)
    }

    pub(super) async fn config_snapshot<'a>(
        &self,
        ip: &'a str,
        id: Option<i64>,
    ) -> Result<Option<Snapshot<'a>>, SnapshotError> {
        let slot = self.slot_readers.read().await;
        let mut tx = self.database.begin().await?;
        let row: Option<Row> = sqlx::query_as(
            "SELECT s.* FROM config_snapshots AS s JOIN devices AS d ON d.id = s.device_id
             WHERE d.ip = ? AND (? IS NULL OR s.id = ?) ORDER BY s.id DESC LIMIT 1",
        )
        .bind(ip)
        .bind(id)
        .bind(id)
        .fetch_optional(&mut *tx)
        .await?;
        let Some(row) = row else {
            return Ok(None);
        };
        let (generation, keys) = self.verified_keyring(&mut tx).await?;
        tx.commit().await?;
        drop(slot);
        let config = row.decrypt(generation, &keys)?.config;
        Ok(Some(Snapshot {
            metadata: (&row).into(),
            ip,
            config_json: config,
        }))
    }
}
