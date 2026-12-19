use crate::{
    queue::poll::poll_sql,
    read_contract::{ExpectedIdentity, Role},
    recovery::StoreError,
    secrets::rotation::password_rotation_unresolved,
    transport::Transport,
};
use zeroize::Zeroizing;

use super::{Inventory, observation::PollFence};

#[derive(Clone, sqlx::FromRow)]
pub(crate) struct PollDevice {
    pub(crate) id: i64,
    pub(crate) revision: i64,
    pub(crate) site_id: i64,
    #[sqlx(default)]
    pub(crate) site_unassigned: bool,
    pub ip: String,
    pub(crate) parent_device_id: Option<i64>,
    pub(crate) vendor: String,
    pub(crate) model: String,
    role: Role,
    secret_id: String,
    secret_version: i64,
    pending_secret: bool,
    pub(crate) verified_serial: Option<String>,
    pub pinned_fingerprint: Option<Vec<u8>>,
    pub(crate) pin_transport: Transport,
    #[sqlx(default)]
    pub(crate) ssh_probe_port: Option<u16>,
    /// Test-overridable poll ports. `None` (the database value) means the
    /// production defaults for the recorded transport.
    #[sqlx(default)]
    pub(crate) target_port: Option<u16>,
    #[sqlx(default)]
    pub(crate) http_probe_port: Option<u16>,
}

impl PollDevice {
    pub(crate) fn at_ip(&self, ip: String) -> Self {
        Self { ip, ..self.clone() }
    }

    /// Placeholder target for probing a CPE that has no saved row yet. The
    /// `unknown` model puts every vendor reader into discovery mode.
    pub(crate) fn peer_probe(ip: String, vendor: &str, site_id: i64) -> Self {
        Self {
            id: 0,
            revision: 0,
            site_id,
            site_unassigned: false,
            ip,
            parent_device_id: None,
            vendor: vendor.to_string(),
            model: "unknown".to_string(),
            role: Role::Cpe,
            secret_id: String::new(),
            secret_version: 0,
            pending_secret: false,
            verified_serial: None,
            pinned_fingerprint: None,
            pin_transport: Transport::Tls,
            ssh_probe_port: None,
            target_port: None,
            http_probe_port: None,
        }
    }

    pub(crate) fn can_probe_ssh(&self) -> bool {
        self.pin_transport == Transport::Tls
            && self.pinned_fingerprint.is_none()
            && self.verified_serial.is_none()
            && self.parent_device_id.is_none()
            && self.vendor.eq_ignore_ascii_case("unknown")
            && self.model.eq_ignore_ascii_case("unknown")
    }

    pub(crate) fn is_ap(&self) -> bool {
        self.role == Role::Ap
    }

    pub(crate) fn is_cpe(&self) -> bool {
        self.role == Role::Cpe
    }

    pub(crate) fn fence(&self) -> PollFence<'_> {
        PollFence {
            device_id: self.id,
            revision: self.revision,
            site_id: self.site_id,
            ip: &self.ip,
            secret_version: self.secret_version,
        }
    }

    pub(crate) fn expected(&self) -> ExpectedIdentity {
        ExpectedIdentity {
            model: self.model.clone(),
            role: self.role,
            verified_serial: self.verified_serial.clone(),
        }
    }
}

impl Inventory {
    pub(crate) async fn destination_is_available(
        &self,
        address: &str,
        device_id: i64,
    ) -> sqlx::Result<bool> {
        sqlx::query_scalar(concat!(
            "SELECT NOT EXISTS (SELECT 1 FROM devices WHERE ip=?1 AND id!=?2)
               AND NOT ",
            crate::firmware::leases::pending_firmware_recovery!("?2")
        ))
        .bind(address)
        .bind(device_id)
        .fetch_one(&self.store.database)
        .await
    }

    pub(crate) async fn cpe_candidates_by_radio_mac(
        &self,
        mac: &str,
    ) -> sqlx::Result<Vec<PollDevice>> {
        sqlx::query_as(concat!(
            "SELECT d.id, d.ip, d.parent_device_id, d.vendor, d.site_id, d.poll_revision AS revision, d.model, d.role,
                    d.secret_id, d.secret_version, 0 AS pending_secret,
                    d.verified_serial, d.pinned_fingerprint, d.pin_transport,
                    trim(st.name) = ? COLLATE NOCASE AS site_unassigned
             FROM device_radio_macs m JOIN devices d ON d.id = m.device_id
             JOIN sites st ON st.id = d.site_id
             JOIN secret_versions s ON s.secret_id = d.secret_id AND s.version = d.secret_version
             WHERE m.mac = ? AND d.role = 'cpe' AND d.vendor COLLATE NOCASE IN ('tachyon', 'cambium')
               AND NOT ",
            password_rotation_unresolved!("d.id"),
            "
             ORDER BY d.id"
        ))
        .bind(super::UNASSIGNED_SITE)
        .bind(mac)
        .fetch_all(&self.store.database)
        .await
    }

    pub(crate) async fn poller_concurrency(&self) -> sqlx::Result<usize> {
        let value: Option<String> =
            sqlx::query_scalar("SELECT value FROM settings WHERE key = 'poller_concurrency'")
                .fetch_optional(&self.store.database)
                .await?;
        let Some(value) = value else {
            return Ok(48);
        };
        match value.parse::<usize>() {
            Ok(parsed) if (4..=128).contains(&parsed) => Ok(parsed),
            _ => {
                tracing::warn!(
                    setting_value = %value,
                    allowed_range = "4..=128",
                    "Invalid poller concurrency setting; using default 48"
                );
                Ok(48)
            }
        }
    }

    pub(crate) async fn due_polls(&self, after: i64) -> sqlx::Result<Vec<(i64, i64, i64, bool)>> {
        let sql = poll_sql(
            "WITH eligible AS (
                 SELECT id, poll_revision, site_id, pinned_fingerprint IS NULL AS first_contact,
                        row_number() OVER (PARTITION BY site_id ORDER BY next_poll_at, id) AS site_rank
                 FROM devices WHERE ",
            concat!(
                " AND pending_fingerprint IS NULL AND next_poll_at <= unixepoch() AND NOT ",
                password_rotation_unresolved!("devices.id"),
                "
             )
             SELECT id, poll_revision, site_id, first_contact FROM eligible
             WHERE site_rank = 1
             ORDER BY CASE WHEN site_id > ? THEN 0 ELSE 1 END, site_id
             LIMIT 128"
            ),
        );
        sqlx::query_as(sql)
            .bind(after)
            .fetch_all(&self.store.database)
            .await
    }

    pub(crate) async fn pollable_target_count(&self) -> sqlx::Result<i64> {
        let sql = poll_sql(
            "SELECT count(*) FROM devices d WHERE ",
            concat!(
                " AND pending_fingerprint IS NULL AND NOT ",
                password_rotation_unresolved!("d.id"),
                " AND EXISTS (
                 SELECT 1 FROM secret_versions s
                 WHERE s.secret_id = d.secret_id AND s.version = d.secret_version
                   AND s.state IN ('pending', 'verified'))",
            ),
        );
        sqlx::query_scalar(sql)
            .fetch_one(&self.store.database)
            .await
    }

    pub(crate) async fn poll_device(
        &self,
        id: i64,
        revision: i64,
    ) -> sqlx::Result<Option<PollDevice>> {
        let sql = poll_sql(
            "SELECT d.id, d.ip, d.parent_device_id, d.vendor, d.site_id, d.poll_revision AS revision, d.model, d.role,
                    d.secret_id, d.secret_version, s.state = 'pending' AS pending_secret,
                    d.verified_serial, d.pinned_fingerprint, d.pin_transport
             FROM devices d JOIN secret_versions s
               ON s.secret_id = d.secret_id AND s.version = d.secret_version
             WHERE d.id = ? AND d.poll_revision = ? AND ",
            concat!(
                " AND d.pending_fingerprint IS NULL AND s.state IN ('pending', 'verified') AND NOT ",
                password_rotation_unresolved!("d.id"),
            ),
        );
        sqlx::query_as(sql)
            .bind(id)
            .bind(revision)
            .fetch_optional(&self.store.database)
            .await
    }

    pub(crate) async fn poll_credential(
        &self,
        device: &PollDevice,
    ) -> Result<Zeroizing<Vec<u8>>, StoreError> {
        self.store
            .secret_for_poll(
                &device.secret_id,
                device.secret_version,
                device.pending_secret,
            )
            .await
    }
}
