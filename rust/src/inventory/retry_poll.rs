use sqlx::{Sqlite, Transaction};

use super::InventoryError;

pub(super) async fn schedule_retry(
    tx: &mut Transaction<'_, Sqlite>,
    id: i64,
) -> Result<(), InventoryError> {
    let (pending, healthy, cooling_down): (bool, bool, bool) = sqlx::query_as(
        "SELECT pending_fingerprint IS NOT NULL, last_error IS NULL,
                poll_retry_after_ms > unixepoch('subsec') * 1000
         FROM devices WHERE id = ?",
    )
    .bind(id)
    .fetch_optional(&mut **tx)
    .await?
    .ok_or(InventoryError::Missing)?;
    if pending {
        return Err(InventoryError::PendingFingerprint);
    }
    if healthy {
        return Err(InventoryError::NoPollError);
    }
    if cooling_down {
        return Err(InventoryError::RetryCooldown);
    }
    sqlx::query(
        "UPDATE devices SET next_poll_at = 0,
         poll_retry_after_ms = CAST(unixepoch('subsec') * 1000 AS INTEGER) + 15000 WHERE id = ?",
    )
    .bind(id)
    .execute(&mut **tx)
    .await?;
    Ok(())
}
