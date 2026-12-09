use serde::Serialize;

use super::{Inventory, InventoryError};

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, sqlx::Type)]
#[serde(rename_all = "lowercase")]
#[sqlx(rename_all = "lowercase")]
pub(crate) enum Status {
    Online,
    Offline,
    Unknown,
}

impl Status {
    pub(super) fn health_index(self) -> usize {
        match self {
            Self::Online => 0,
            Self::Unknown => 1,
            Self::Offline => 2,
        }
    }
}

impl Inventory {
    /// Record a poll result at the UTC Unix second when the poll finished.
    ///
    /// A missing device or a future observation returns an error. Older and
    /// duplicate observations succeed without replacing the current result.
    #[cfg_attr(
        not(test),
        expect(dead_code, reason = "B4 calls this service to save poll results")
    )]
    pub(crate) async fn record_status(
        &self,
        id: i64,
        online: bool,
        observed_at: i64,
    ) -> Result<(), InventoryError> {
        let mut tx = self.store.database.begin_with("BEGIN IMMEDIATE").await?;
        let (previous, now): (Option<i64>, i64) =
            sqlx::query_as("SELECT observed_at, unixepoch() FROM devices WHERE id = ?")
                .bind(id)
                .fetch_optional(&mut *tx)
                .await?
                .ok_or(InventoryError::Missing)?;
        if !(0..=now).contains(&observed_at) {
            return Err(InventoryError::Input);
        }
        if previous.is_some_and(|previous| previous >= observed_at) {
            return Ok(());
        }
        let status = if online {
            Status::Online
        } else {
            Status::Offline
        };
        sqlx::query(
            "UPDATE devices SET measured_status = ?, observed_at = ?,
             last_seen_at = CASE WHEN ? THEN ? ELSE last_seen_at END WHERE id = ?",
        )
        .bind(status)
        .bind(observed_at)
        .bind(online)
        .bind(observed_at)
        .bind(id)
        .execute(&mut *tx)
        .await?;
        tx.commit().await?;
        self.revision.send_replace(());
        Ok(())
    }
}
