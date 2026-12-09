use serde::Serialize;
use sqlx::SqliteConnection;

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
    #[cfg(test)]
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
        if Self::fresh_status(observed_at, previous, now)? {
            Self::write_status(&mut tx, id, online, observed_at).await?;
            tx.commit().await?;
            self.revision.send_replace(());
        }
        Ok(())
    }

    pub(super) fn fresh_status(
        at: i64,
        previous: Option<i64>,
        now: i64,
    ) -> Result<bool, InventoryError> {
        if !(0..=now).contains(&at) {
            return Err(InventoryError::Input);
        }
        Ok(previous.is_none_or(|previous| previous < at))
    }

    pub(super) async fn write_status(
        conn: &mut SqliteConnection,
        id: i64,
        online: bool,
        observed_at: i64,
    ) -> sqlx::Result<()> {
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
        .execute(conn)
        .await?;
        Ok(())
    }
}
