use zeroize::Zeroizing;

use crate::read_contract::Fingerprint;

use super::{Inventory, InventoryError};

/// A verified identity read from a newly discovered CPE.
pub(crate) struct VerifiedAutoCpe {
    pub serial: String,
    pub firmware: String,
    pub observed_at: i64,
    pub interface_macs: Vec<String>,
}

/// Everything needed to persist one CPE reported by a trusted AP.
pub(crate) struct AutoOnboardCpe<'a> {
    pub ap_id: i64,
    pub ap_revision: i64,
    pub site_id: i64,
    pub ap_ip: &'a str,
    pub ap_secret_version: i64,
    pub ip: &'a str,
    pub mac: &'a str,
    pub vendor: &'a str,
    pub model: &'a str,
    pub pin: Fingerprint,
    /// The parent AP credential payload, staged under a new secret id so a
    /// later per-CPE rotation never mutates the AP secret. Never logged.
    pub credential: &'a [u8],
    pub verified: Option<VerifiedAutoCpe>,
}

impl Inventory {
    /// Refresh display metadata only for the same AP, radio MAC and address.
    pub(crate) async fn record_peer_hint(
        &self,
        ap: &super::observation::PollFence<'_>,
        mac: &str,
        address: std::net::IpAddr,
        peer: &crate::read_contract::AssociatedPeer,
    ) -> sqlx::Result<()> {
        let changed = sqlx::query(
            "INSERT INTO ap_peer_hints (device_id, ap_id, mac, ip, model, firmware, system_name)
             SELECT d.id, a.id, m.mac, d.ip, ?1, ?2, ?3
             FROM device_radio_macs m JOIN devices d ON d.id = m.device_id
             JOIN devices a ON a.id = d.parent_device_id
             WHERE m.mac = ?4 AND d.ip = ?5 AND d.role = 'cpe'
               AND d.verified_serial IS NULL AND d.vendor = 'unknown' AND d.model = 'unknown'
               AND a.id = ?6 AND a.role = 'ap' AND a.poll_revision = ?7
               AND a.site_id = ?8 AND a.ip = ?9 AND a.secret_version = ?10
             ON CONFLICT(device_id) DO UPDATE SET
               ap_id = excluded.ap_id, mac = excluded.mac, ip = excluded.ip,
               model = excluded.model, firmware = excluded.firmware, system_name = excluded.system_name
             WHERE (ap_id, mac, ip, model, firmware, system_name) IS NOT
                   (excluded.ap_id, excluded.mac, excluded.ip, excluded.model, excluded.firmware, excluded.system_name)"
        )
        .bind(&peer.model).bind(&peer.firmware).bind(&peer.system_name)
        .bind(mac).bind(address.to_string())
        .bind(ap.device_id).bind(ap.revision).bind(ap.site_id).bind(ap.ip).bind(ap.secret_version)
        .execute(&self.store.database).await?;
        if changed.rows_affected() > 0 {
            self.publish_poll_observation();
        }
        Ok(())
    }

    /// True when the MAC or the IP already belongs to a saved device.
    pub(crate) async fn cpe_onboarding_blocker(
        &self,
        mac: &str,
        ip: &str,
    ) -> Result<bool, InventoryError> {
        let mut tx = self.store.database.begin().await?;
        let blocked: bool = sqlx::query_scalar(
            "SELECT EXISTS(SELECT 1 FROM device_radio_macs WHERE mac = ?)
             OR EXISTS(SELECT 1 FROM devices WHERE ip = ?)",
        )
        .bind(mac)
        .bind(ip)
        .fetch_one(&mut *tx)
        .await?;
        tx.rollback().await?;
        Ok(blocked)
    }

    /// Persist a CPE first seen through a trusted AP, in one immediate
    /// transaction. Returns the new device id, or `None` when the AP fence
    /// went stale or the MAC/IP was registered meanwhile.
    pub(crate) async fn auto_onboard_cpe(
        &self,
        input: AutoOnboardCpe<'_>,
    ) -> Result<Option<i64>, InventoryError> {
        use super::observation::valid_device_text;

        if !valid_device_text(input.model)
            || input.verified.as_ref().is_some_and(|proof| {
                !valid_device_text(&proof.serial) || !valid_device_text(&proof.firmware)
            })
        {
            return Ok(None);
        }
        let credential = Zeroizing::new(input.credential.to_vec());
        let mut tx = self.store.database.begin_with("BEGIN IMMEDIATE").await?;
        if !ap_current(&mut tx, &input).await? || onboard_blocked(&mut tx, &input).await? {
            tx.rollback().await?;
            return Ok(None);
        }
        let secret_id: String =
            sqlx::query_scalar("SELECT 'inventory.' || lower(hex(randomblob(16)))")
                .fetch_one(&mut *tx)
                .await?;
        let version = self
            .store
            .stage_secret_in(&mut tx, &secret_id, &credential)
            .await?;
        if input.verified.is_some() {
            self.store
                .verify_secret_in(&mut tx, &secret_id, version)
                .await?;
        }
        let actor = format!("ap-peer:{}", input.ap_id);
        let (action, last_error, serial, firmware, observed_at, macs) = match &input.verified {
            Some(verified) => (
                "cpe.auto_discovered",
                None,
                Some(verified.serial.as_str()),
                Some(verified.firmware.as_str()),
                Some(verified.observed_at),
                verified.interface_macs.as_slice(),
            ),
            None => (
                "cpe.auto_discovered_auth_failed",
                Some("authentication_failed"),
                None,
                None,
                None,
                [].as_slice(),
            ),
        };
        let id: i64 = sqlx::query_scalar(
            "INSERT INTO devices (ip, site_id, vendor, model, role, parent_device_id,
                 secret_id, secret_version, pinned_fingerprint, pin_approved_by,
                 pin_approved_at, verified_serial, firmware_version, last_seen_at,
                 observed_at, measured_status, last_error, next_poll_at)
             VALUES (?, ?, ?, ?, 'cpe', ?, ?, ?, ?, ?, unixepoch(), ?, ?, ?, ?, ?, ?,
                 CASE WHEN ? THEN 0 ELSE unixepoch() + 86400 END)
             RETURNING id",
        )
        .bind(input.ip)
        .bind(input.site_id)
        .bind(input.vendor)
        .bind(input.model)
        .bind(input.ap_id)
        .bind(&secret_id)
        .bind(version)
        .bind(input.pin.as_slice())
        .bind(&actor)
        .bind(serial)
        .bind(firmware)
        .bind(observed_at)
        .bind(observed_at)
        .bind(input.verified.is_some().then_some("online"))
        .bind(last_error)
        .bind(input.verified.is_some())
        .fetch_one(&mut *tx)
        .await?;
        register_macs(&mut tx, id, input.mac, macs).await?;
        sqlx::query(
            "INSERT INTO audit_events (actor, request_id, action, target) VALUES (?, '', ?, ?)",
        )
        .bind(&actor)
        .bind(action)
        .bind(input.ip)
        .execute(&mut *tx)
        .await?;
        tx.commit().await?;
        self.publish_poll_observation();
        Ok(Some(id))
    }
}

async fn ap_current(
    tx: &mut sqlx::Transaction<'_, sqlx::Sqlite>,
    input: &AutoOnboardCpe<'_>,
) -> Result<bool, InventoryError> {
    Ok(sqlx::query_scalar(
        "SELECT EXISTS(SELECT 1 FROM devices WHERE id = ? AND poll_revision = ?
             AND site_id = ? AND ip = ? AND secret_version = ? AND role = 'ap')",
    )
    .bind(input.ap_id)
    .bind(input.ap_revision)
    .bind(input.site_id)
    .bind(input.ap_ip)
    .bind(input.ap_secret_version)
    .fetch_one(&mut **tx)
    .await?)
}

async fn onboard_blocked(
    tx: &mut sqlx::Transaction<'_, sqlx::Sqlite>,
    input: &AutoOnboardCpe<'_>,
) -> Result<bool, InventoryError> {
    Ok(sqlx::query_scalar(
        "SELECT EXISTS(SELECT 1 FROM device_radio_macs WHERE mac = ?)
         OR EXISTS(SELECT 1 FROM devices WHERE ip = ?)",
    )
    .bind(input.mac)
    .bind(input.ip)
    .fetch_one(&mut **tx)
    .await?)
}

pub(super) fn is_usable_radio_mac(mac: &str) -> bool {
    let trimmed = mac.trim();
    if trimmed.is_empty() {
        return false;
    }
    let digits: String = trimmed
        .chars()
        .filter(|ch| !matches!(ch, ':' | '-' | '.'))
        .collect();
    !(digits.len() == 12 && digits.bytes().all(|byte| byte == b'0'))
}

async fn register_macs(
    tx: &mut sqlx::Transaction<'_, sqlx::Sqlite>,
    device_id: i64,
    peer_mac: &str,
    macs: &[String],
) -> Result<(), InventoryError> {
    let mut registered = Vec::new();
    if is_usable_radio_mac(peer_mac) {
        registered.push(peer_mac.to_string());
    }
    for mac in macs {
        let mac = mac.trim().to_ascii_lowercase();
        if is_usable_radio_mac(&mac) && !registered.contains(&mac) {
            registered.push(mac);
        }
    }
    for mac in &registered {
        // Never steal a MAC another device already owns. The peer MAC
        // passed the onboarding blocker check, but a verified identity
        // can also report interface MACs that belong elsewhere.
        sqlx::query(
            "INSERT INTO device_radio_macs (device_id, mac) SELECT ?, ?
             WHERE NOT EXISTS (SELECT 1 FROM device_radio_macs WHERE mac = ?)",
        )
        .bind(device_id)
        .bind(mac)
        .bind(mac)
        .execute(&mut **tx)
        .await?;
    }
    Ok(())
}

#[cfg(test)]
mod tests;
