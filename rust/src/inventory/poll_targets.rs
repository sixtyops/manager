use crate::{
    queue::poll::tachyon_poll_sql,
    read_contract::{ExpectedIdentity, Role},
    recovery::StoreError,
};
use zeroize::Zeroizing;

use super::{Inventory, observation::PollFence};

#[derive(sqlx::FromRow)]
pub(crate) struct PollDevice {
    id: i64,
    revision: i64,
    site_id: i64,
    pub ip: String,
    model: String,
    role: super::Role,
    secret_id: String,
    secret_version: i64,
    pending_secret: bool,
    verified_serial: Option<String>,
    pub pinned_fingerprint: Option<Vec<u8>>,
}

impl PollDevice {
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
            role: match self.role {
                super::Role::Ap => Role::Ap,
                super::Role::Cpe => Role::Cpe,
            },
            verified_serial: self.verified_serial.clone(),
        }
    }
}

impl Inventory {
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
        let sql = tachyon_poll_sql!(
            "WITH eligible AS (
                 SELECT id, poll_revision, site_id, pinned_fingerprint IS NULL AS first_contact,
                        row_number() OVER (PARTITION BY site_id ORDER BY next_poll_at, id) AS site_rank
                 FROM devices WHERE ",
            " AND pending_fingerprint IS NULL AND next_poll_at <= unixepoch()
             )
             SELECT id, poll_revision, site_id, first_contact FROM eligible
             WHERE site_rank = 1
             ORDER BY CASE WHEN site_id > ? THEN 0 ELSE 1 END, site_id
             LIMIT 128"
        );
        sqlx::query_as(sql)
            .bind(after)
            .fetch_all(&self.store.database)
            .await
    }

    pub(crate) async fn pollable_target_count(&self) -> sqlx::Result<i64> {
        let sql = tachyon_poll_sql!(
            "SELECT count(*) FROM devices d WHERE ",
            " AND pending_fingerprint IS NULL AND EXISTS (
                 SELECT 1 FROM secret_versions s
                 WHERE s.secret_id = d.secret_id AND s.version = d.secret_version
                   AND s.state IN ('pending', 'verified'))"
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
        let sql = tachyon_poll_sql!(
            "SELECT d.id, d.ip, d.site_id, d.poll_revision AS revision, d.model, d.role,
                    d.secret_id, d.secret_version, s.state = 'pending' AS pending_secret,
                    d.verified_serial, d.pinned_fingerprint
             FROM devices d JOIN secret_versions s
               ON s.secret_id = d.secret_id AND s.version = d.secret_version
             WHERE d.id = ? AND d.poll_revision = ? AND ",
            " AND d.pending_fingerprint IS NULL AND s.state IN ('pending', 'verified')"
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
