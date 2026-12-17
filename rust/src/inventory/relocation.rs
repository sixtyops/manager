use std::net::IpAddr;

use crate::queue::poll::poll_sql;

use super::{Inventory, InventoryError, observation::PollFence, poll_targets::PollDevice};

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
                 AND vendor COLLATE NOCASE IN ('tachyon', 'cambium')
                 AND vendor = (SELECT vendor FROM devices WHERE id = ?) COLLATE NOCASE)",
        )
        .bind(ap.device_id)
        .bind(ap.revision)
        .bind(ap.site_id)
        .bind(ap.ip)
        .bind(ap.secret_version)
        .bind(cpe.device_id)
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
            "UPDATE devices SET ip = ?, site_id = CASE
                 WHEN site_id = (SELECT ap.site_id FROM devices ap WHERE ap.id = devices.parent_device_id)
                   OR site_id IN (SELECT id FROM sites WHERE trim(name) = ? COLLATE NOCASE)
                 THEN ? ELSE site_id END, parent_device_id = ?,
                 poll_revision = poll_revision + 1, observed_at = ?, last_seen_at = ?,
                 measured_status = 'online', last_error = NULL, next_poll_at = unixepoch() + 90
             WHERE id = ? AND poll_revision = ? AND site_id = ? AND ip = ?
               AND secret_version = ? AND verified_serial = ? AND role = 'cpe'
               AND EXISTS (SELECT 1 FROM device_radio_macs WHERE device_id = ? AND mac = ?)",
        )
        .bind(address)
        .bind(super::UNASSIGNED_SITE)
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

    pub(crate) async fn missing_parent_ap(
        &self,
        ap_id: i64,
    ) -> Result<Option<PollDevice>, InventoryError> {
        let sql = poll_sql(
            "SELECT d.id, d.ip, d.parent_device_id, d.vendor, d.site_id, d.poll_revision AS revision, d.model, d.role,
                    d.secret_id, d.secret_version, s.state = 'pending' AS pending_secret,
                    d.verified_serial, d.pinned_fingerprint, d.pin_transport
             FROM devices d JOIN secret_versions s
               ON s.secret_id = d.secret_id AND s.version = d.secret_version
             WHERE d.id = ? AND ",
            " AND d.pending_fingerprint IS NULL AND s.state IN ('pending', 'verified')
               AND d.role = 'ap' AND d.pinned_fingerprint IS NOT NULL
               AND d.verified_serial IS NOT NULL AND trim(d.verified_serial) != ''
               AND (d.measured_status IS NULL OR d.measured_status != 'online'
                    OR d.last_error IS NOT NULL)"
        );
        Ok(sqlx::query_as(sql)
            .bind(ap_id)
            .fetch_optional(&self.store.database)
            .await?)
    }

    pub(crate) async fn commit_ap_move(
        &self,
        ap: &PollFence<'_>,
        cpe_id: i64,
        serial: &str,
        new_ip: IpAddr,
        observed_at: i64,
    ) -> Result<bool, InventoryError> {
        let new_ip = new_ip.to_string();
        if new_ip == ap.ip || serial.trim().is_empty() {
            return Ok(false);
        }
        let mut tx = self.store.database.begin_with("BEGIN IMMEDIATE").await?;
        let ap_current: bool = sqlx::query_scalar(
            "SELECT EXISTS(SELECT 1 FROM devices WHERE id = ? AND poll_revision = ?
                 AND site_id = ? AND ip = ? AND secret_version = ? AND role = 'ap'
                 AND verified_serial = ? AND pinned_fingerprint IS NOT NULL
                 AND pending_fingerprint IS NULL
                 AND (measured_status IS NULL OR measured_status != 'online'
                      OR last_error IS NOT NULL))",
        )
        .bind(ap.device_id)
        .bind(ap.revision)
        .bind(ap.site_id)
        .bind(ap.ip)
        .bind(ap.secret_version)
        .bind(serial)
        .fetch_one(&mut *tx)
        .await?;
        let taken: bool =
            sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM devices WHERE ip = ? AND id != ?)")
                .bind(&new_ip)
                .bind(ap.device_id)
                .fetch_one(&mut *tx)
                .await?;
        let cpe_parented: bool = sqlx::query_scalar(
            "SELECT EXISTS(SELECT 1 FROM devices WHERE id = ? AND role = 'cpe'
                 AND parent_device_id = ?)",
        )
        .bind(cpe_id)
        .bind(ap.device_id)
        .fetch_one(&mut *tx)
        .await?;
        if !ap_current || taken || !cpe_parented {
            tx.rollback().await?;
            return Ok(false);
        }
        let updated = sqlx::query(
            "UPDATE devices SET ip = ?, last_seen_at = ?, observed_at = ?,
                 poll_revision = poll_revision + 1, measured_status = 'online',
                 last_error = NULL, next_poll_at = 0
             WHERE id = ? AND poll_revision = ? AND site_id = ? AND ip = ?
               AND secret_version = ? AND verified_serial = ? AND role = 'ap'
               AND pinned_fingerprint IS NOT NULL AND pending_fingerprint IS NULL
               AND (measured_status IS NULL OR measured_status != 'online'
                    OR last_error IS NOT NULL)",
        )
        .bind(&new_ip)
        .bind(observed_at)
        .bind(observed_at)
        .bind(ap.device_id)
        .bind(ap.revision)
        .bind(ap.site_id)
        .bind(ap.ip)
        .bind(ap.secret_version)
        .bind(serial)
        .execute(&mut *tx)
        .await?;
        let moved = updated.rows_affected() == 1;
        if moved {
            sqlx::query(
                "INSERT INTO audit_events (actor, request_id, action, target) VALUES (?, '', ?, ?)",
            )
            .bind(format!("cpe-peer:{cpe_id}"))
            .bind("ap.relocated")
            .bind(format!("ap:{}:{}->{}", ap.device_id, ap.ip, new_ip))
            .execute(&mut *tx)
            .await?;
        }
        tx.commit().await?;
        if moved {
            self.publish_poll_observation();
        }
        Ok(moved)
    }
}

#[cfg(test)]
mod tests;
