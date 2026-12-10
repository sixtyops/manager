use std::net::IpAddr;

use super::{Inventory, observation::PollFence};

impl Inventory {
    pub(crate) async fn commit_cpe_move(
        &self,
        ap: &PollFence<'_>,
        cpe: &PollFence<'_>,
        serial: &str,
        mac: &str,
        address: IpAddr,
        observed_at: i64,
    ) -> sqlx::Result<bool> {
        let mut tx = self.store.database.begin_with("BEGIN IMMEDIATE").await?;
        let ap_current: bool = sqlx::query_scalar(
            "SELECT EXISTS(SELECT 1 FROM devices WHERE id = ? AND poll_revision = ?
                 AND site_id = ? AND ip = ? AND secret_version = ? AND role = 'ap'
                 AND vendor = 'tachyon' COLLATE NOCASE)",
        )
        .bind(ap.device_id)
        .bind(ap.revision)
        .bind(ap.site_id)
        .bind(ap.ip)
        .bind(ap.secret_version)
        .fetch_one(&mut *tx)
        .await?;
        if !ap_current {
            tx.rollback().await?;
            return Ok(false);
        }

        let matches: Vec<i64> = sqlx::query_scalar(
            "SELECT m.device_id FROM device_radio_macs m JOIN devices d ON d.id = m.device_id
             WHERE m.mac = ? AND d.role = 'cpe' ORDER BY m.device_id",
        )
        .bind(mac)
        .fetch_all(&mut *tx)
        .await?;
        if matches.as_slice() != [cpe.device_id] {
            tx.rollback().await?;
            return Ok(false);
        }

        let address = address.to_string();
        let other_owner: Option<i64> =
            sqlx::query_scalar("SELECT id FROM devices WHERE ip = ? AND id != ?")
                .bind(&address)
                .bind(cpe.device_id)
                .fetch_optional(&mut *tx)
                .await?;
        if other_owner.is_some() {
            tx.rollback().await?;
            return Ok(false);
        }

        let updated = sqlx::query(
            "UPDATE devices SET ip = ?, site_id = ?, parent_device_id = ?,
                 poll_revision = poll_revision + 1, observed_at = ?, last_seen_at = ?,
                 measured_status = 'online', last_error = NULL, next_poll_at = unixepoch() + 90
             WHERE id = ? AND poll_revision = ? AND site_id = ? AND ip = ?
               AND secret_version = ? AND verified_serial = ? AND role = 'cpe'
               AND EXISTS (SELECT 1 FROM device_radio_macs WHERE device_id = ? AND mac = ?)",
        )
        .bind(address)
        .bind(ap.site_id)
        .bind(ap.device_id)
        .bind(observed_at)
        .bind(observed_at)
        .bind(cpe.device_id)
        .bind(cpe.revision)
        .bind(cpe.site_id)
        .bind(cpe.ip)
        .bind(cpe.secret_version)
        .bind(serial)
        .bind(cpe.device_id)
        .bind(mac)
        .execute(&mut *tx)
        .await?;
        let moved = updated.rows_affected() == 1;
        tx.commit().await?;
        if moved {
            self.publish_poll_observation();
        }
        Ok(moved)
    }
}

#[cfg(test)]
mod tests;
