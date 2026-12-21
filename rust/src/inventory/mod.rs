pub(crate) mod cpe_onboarding;
pub(crate) mod observation;
pub(crate) mod poll_targets;
pub(crate) mod probe;
mod realtime;
mod relocation;
mod retry_poll;
pub(crate) mod snmp_sync;
mod snooze;
mod status;
mod topology;
mod web;

#[cfg(test)]
mod tests;

use std::net::IpAddr;

use serde::{Deserialize, Serialize};
use sqlx::{Sqlite, Transaction};
use thiserror::Error;
use tokio::sync::watch;
use zeroize::Zeroizing;

use crate::{
    auth::{AuthError, InventoryActor},
    read_contract::Role,
    recovery::{SecretStore, StoreError},
    transport::Transport,
};

pub(super) use web::router;

const MAX_SUBSCRIBERS: u32 = 32;

#[derive(Debug, Error)]
pub(crate) enum InventoryError {
    #[error("Check the submitted inventory fields.")]
    Input,
    #[error("Only administrators and operators can change inventory.")]
    Forbidden,
    #[error("The inventory record does not exist.")]
    Missing,
    #[error("An inventory field conflicts with a saved record or reference.")]
    Conflict,
    #[error("This action requires an administrator.")]
    AdminRequired,
    #[error("Approve the pending fingerprint before retrying the poll.")]
    PendingFingerprint,
    #[error("The device has no poll error.")]
    NoPollError,
    #[error("Wait 15 seconds between poll retries.")]
    RetryCooldown,
    #[error("The inventory database is unavailable.")]
    Database(#[source] sqlx::Error),
    #[error(transparent)]
    Secret(#[from] StoreError),
    #[error(transparent)]
    Audit(#[from] AuthError),
}

impl From<sqlx::Error> for InventoryError {
    fn from(error: sqlx::Error) -> Self {
        if error.as_database_error().is_some_and(|error| {
            use sqlx::error::ErrorKind;
            matches!(
                error.kind(),
                ErrorKind::UniqueViolation
                    | ErrorKind::ForeignKeyViolation
                    | ErrorKind::CheckViolation
            )
        }) {
            return Self::Conflict;
        }
        Self::Database(error)
    }
}

#[derive(Deserialize, PartialEq, Serialize, sqlx::FromRow)]
struct SiteFields {
    name: Option<String>,
    location: Option<String>,
    latitude: Option<f64>,
    longitude: Option<f64>,
}

#[derive(PartialEq, Serialize, sqlx::FromRow)]
struct Site {
    #[serde(skip_serializing_if = "Option::is_none")]
    snooze_until: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    snooze_reason: Option<String>,
    id: i64,
    #[serde(flatten)]
    #[sqlx(flatten)]
    fields: SiteFields,
}

/// Device create/update fields. Only `ip`, `username`, and `password` are
/// required; omitted site, vendor, model, and role fall back to the existing
/// record on update, or to auto-discovery placeholders on create.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct DeviceInput {
    ip: IpAddr,
    site_id: Option<i64>,
    vendor: Option<String>,
    model: Option<String>,
    role: Option<Role>,
    parent_device_id: Option<i64>,
    username: Option<Zeroizing<String>>,
    password: Option<Zeroizing<String>>,
    approved_fingerprint: Option<String>,
    approved_endpoint: Option<probe::Endpoint>,
}

impl DeviceInput {
    fn inline_transport(&self) -> Result<Transport, InventoryError> {
        let Some(endpoint) = self.approved_endpoint else {
            return Ok(Transport::Tls);
        };
        if self.approved_fingerprint.is_none()
            || endpoint.ip.to_canonical() != self.ip.to_canonical()
        {
            return Err(InventoryError::Input);
        }
        let transport = endpoint.checked_transport()?;
        if transport == Transport::Ssh
            && (self.vendor.as_deref().is_some_and(|vendor| {
                !vendor.eq_ignore_ascii_case(AUTO_DISCOVERED)
                    && !vendor.eq_ignore_ascii_case("mikrotik")
            }) || self.role.is_some_and(|role| role != Role::Router)
                || self.parent_device_id.is_some())
        {
            return Err(InventoryError::Input);
        }
        Ok(transport)
    }
}

const UNASSIGNED_SITE: &str = "Unassigned";
const AUTO_DISCOVERED: &str = "unknown";

#[derive(Serialize, sqlx::FromRow)]
struct Device {
    #[serde(skip_serializing_if = "Option::is_none")]
    snooze_until: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    snooze_reason: Option<String>,
    id: i64,
    ip: String,
    site_id: i64,
    vendor: String,
    model: String,
    role: Role,
    parent_device_id: Option<i64>,
    status: status::Status,
    last_seen_at: Option<i64>,
    #[serde(rename = "last_seen")]
    #[sqlx(default)]
    last_seen: Option<i64>,
    #[sqlx(default)]
    last_error: Option<String>,
    next_poll_at: i64,
    #[sqlx(default)]
    firmware_version: Option<String>,
    #[sqlx(default)]
    hostname: Option<String>,
    #[sqlx(default)]
    observed_snmp_location: Option<String>,
    #[sqlx(default)]
    snmp_location_mismatch: bool,
    #[sqlx(default)]
    pending_fingerprint: Option<String>,
    pin_transport: Transport,
    #[sqlx(default)]
    pinned: bool,
    /// Ordinary polls and backups skip the device until the rotation resolves.
    #[sqlx(default)]
    credential_rotation_pending: bool,
    #[sqlx(default)]
    #[serde(skip_serializing_if = "Option::is_none")]
    credential_rotation_reason: Option<String>,
    #[sqlx(default)]
    #[serde(skip_serializing_if = "Option::is_none")]
    credential_rotation_since: Option<i64>,
}

enum Change {
    SaveSite(Option<i64>, SiteFields),
    SaveDevice(Option<i64>, DeviceInput),
    RetryPoll(i64),
    DeleteSite(i64),
    DeleteDevice(i64),
}

#[derive(Clone)]
pub(crate) struct Inventory {
    store: SecretStore,
    pub(crate) manager_bind_ip: Option<std::net::IpAddr>,
    revision: watch::Sender<()>,
    job_revision: watch::Sender<()>,
    subscribers: std::sync::Arc<tokio::sync::Semaphore>,
}

impl Inventory {
    pub(crate) fn new(store: SecretStore, job_revision: watch::Sender<()>) -> Self {
        Self {
            store,
            manager_bind_ip: None,
            revision: watch::channel(()).0,
            job_revision,
            subscribers: std::sync::Arc::new(tokio::sync::Semaphore::new(MAX_SUBSCRIBERS as usize)),
        }
    }

    pub(super) async fn drain_subscribers(&self) {
        let _all_permits = self.subscribers.acquire_many(MAX_SUBSCRIBERS).await;
    }

    async fn sites(&self, limit: i64, offset: i64) -> Result<Vec<Site>, InventoryError> {
        Ok(sqlx::query_as("SELECT id, name, location, latitude, longitude,
                CASE WHEN firmware_snooze_until > unixepoch() THEN firmware_snooze_until END AS snooze_until,
                CASE WHEN firmware_snooze_until > unixepoch() THEN firmware_snooze_reason END AS snooze_reason
                FROM sites ORDER BY id LIMIT ? OFFSET ?")
            .bind(limit)
            .bind(offset)
            .fetch_all(&self.store.database)
            .await?)
    }

    async fn devices(
        &self,
        role: &str,
        site: Option<i64>,
        limit: i64,
        offset: i64,
    ) -> Result<Vec<Device>, InventoryError> {
        Ok(sqlx::query_as(
            "SELECT s.*, s.last_seen_at AS last_seen, d.firmware_version, d.last_error, d.next_poll_at,
                    CASE WHEN d.pending_fingerprint IS NULL THEN NULL ELSE lower(hex(d.pending_fingerprint)) END AS pending_fingerprint,
                    (d.pinned_fingerprint IS NOT NULL) AS pinned, d.pin_transport,
                    d.hostname, d.observed_snmp_location,
                    CASE WHEN d.firmware_snooze_until > unixepoch() THEN d.firmware_snooze_until END AS snooze_until,
                    CASE WHEN d.firmware_snooze_until > unixepoch() THEN d.firmware_snooze_reason END AS snooze_reason,
                    CASE WHEN d.observed_snmp_location IS NOT NULL
                              AND trim(d.observed_snmp_location) <> ''
                              AND lower(trim(st.name)) <> 'unassigned'
                              AND lower(trim(d.observed_snmp_location)) <> lower(trim(st.name))
                         THEN 1 ELSE 0 END AS snmp_location_mismatch,
                    r.id IS NOT NULL AS credential_rotation_pending,
                    r.state AS credential_rotation_reason,
                    r.created_at AS credential_rotation_since
             FROM inventory_device_state s JOIN devices d ON d.id = s.id
             JOIN sites st ON st.id = d.site_id
             LEFT JOIN password_rotations r ON r.device_id = d.id
                 AND r.state IN ('staged', 'dispatched', 'recovery_pending')
             WHERE s.role = ? AND (? IS NULL OR s.site_id = ?) ORDER BY s.id LIMIT ? OFFSET ?",
        )
        .bind(role)
        .bind(site)
        .bind(site)
        .bind(limit)
        .bind(offset)
        .fetch_all(&self.store.database)
        .await?)
    }

    async fn change(&self, actor: &InventoryActor, change: Change) -> Result<i64, InventoryError> {
        if matches!(change, Change::RetryPoll(_)) && !actor.is_admin() {
            return Err(InventoryError::AdminRequired);
        }
        if !actor.can_write() {
            return Err(InventoryError::Forbidden);
        }
        let mut tx = self.store.database.begin_with("BEGIN IMMEDIATE").await?;
        let (id, action) = match change {
            Change::SaveSite(id, fields) => (
                save_site(&mut tx, id, fields).await?,
                if id.is_some() {
                    "site.updated"
                } else {
                    "site.created"
                },
            ),
            Change::SaveDevice(id, mut input) => {
                if !actor.is_admin()
                    && (id.is_none()
                        || input.username.is_some()
                        || input.password.is_some()
                        || input.approved_fingerprint.is_some())
                {
                    return Err(InventoryError::Forbidden);
                }
                let approved_pin = match &input.approved_fingerprint {
                    Some(value) => {
                        Some(probe::parse_fingerprint(value).ok_or(InventoryError::Input)?)
                    }
                    None => None,
                };
                if approved_pin.is_some() {
                    // Inline trust is create-only and admin-only. Re-pinning
                    // an existing device must use pin-approval, which checks
                    // the recorded pending fingerprint.
                    if id.is_some() {
                        return Err(InventoryError::Input);
                    }
                }
                let transport = input.inline_transport()?;
                if transport == Transport::Ssh {
                    input.role = Some(Role::Router);
                }
                let device_id = self.save_device(&mut tx, id, input).await?;
                if let Some(pin) = approved_pin {
                    sqlx::query(
                        "UPDATE devices SET pinned_fingerprint = ?1, pending_fingerprint = NULL,
                         pin_approved_by = ?2, pin_approved_at = unixepoch(), next_poll_at = 0, pin_transport = ?4
                         WHERE id = ?3",
                    )
                    .bind(pin.as_slice())
                    .bind(actor.identity().1)
                    .bind(device_id)
                    .bind(transport)
                    .execute(&mut *tx)
                    .await?;
                    actor
                        .record(&mut tx, "device.pin_approved", device_id)
                        .await?;
                }
                (
                    device_id,
                    if id.is_some() {
                        "device.updated"
                    } else {
                        "device.created"
                    },
                )
            }
            Change::RetryPoll(id) => {
                retry_poll::schedule_retry(&mut tx, id).await?;
                (id, "device.poll_retry_scheduled")
            }
            Change::DeleteSite(id) | Change::DeleteDevice(id) => {
                if matches!(change, Change::DeleteDevice(_)) && !actor.is_admin() {
                    return Err(InventoryError::Forbidden);
                }
                let (query, action) = if matches!(change, Change::DeleteSite(_)) {
                    ("DELETE FROM sites WHERE id = ?", "site.deleted")
                } else {
                    let reserved: bool = sqlx::query_scalar(
                        "SELECT EXISTS (SELECT 1 FROM config_write_attempts
                         WHERE outcome IS NULL AND (target_id = ?1 OR ap_id = ?1))",
                    )
                    .bind(id)
                    .fetch_one(&mut *tx)
                    .await?;
                    if reserved {
                        return Err(InventoryError::Conflict);
                    }
                    ("DELETE FROM devices WHERE id = ?", "device.deleted")
                };
                if sqlx::query(query)
                    .bind(id)
                    .execute(&mut *tx)
                    .await?
                    .rows_affected()
                    == 0
                {
                    return Ok(id);
                }
                (id, action)
            }
        };
        actor.record(&mut tx, action, id).await?;
        tx.commit().await?;
        self.revision.send_replace(());
        Ok(id)
    }

    async fn save_device(
        &self,
        tx: &mut Transaction<'_, Sqlite>,
        id: Option<i64>,
        input: DeviceInput,
    ) -> Result<i64, InventoryError> {
        let credentials = match (&input.username, &input.password) {
            (Some(username), Some(password)) if !username.is_empty() && !password.is_empty() => {
                Some(Zeroizing::new(
                    serde_json::to_vec(&Credentials { username, password })
                        .map_err(|_| InventoryError::Input)?,
                ))
            }
            (None, None) if id.is_some() => None,
            _ => return Err(InventoryError::Input),
        };
        for field in [&input.vendor, &input.model] {
            if field.as_deref().is_some_and(|v| v.trim().is_empty()) {
                return Err(InventoryError::Input);
            }
        }
        let existing: Option<(String, i64, String, String, Role)> = match id {
            Some(id) => Some(
                sqlx::query_as(
                    "SELECT secret_id, site_id, vendor, model, role FROM devices WHERE id = ?",
                )
                .bind(id)
                .fetch_optional(&mut **tx)
                .await?
                .ok_or(InventoryError::Missing)?,
            ),
            None => None,
        };
        let secret_id: String = if let Some((secret_id, _, _, _, _)) = &existing {
            secret_id.clone()
        } else {
            sqlx::query_scalar("SELECT 'inventory.' || lower(hex(randomblob(16)))")
                .fetch_one(&mut **tx)
                .await?
        };
        let vendor = input
            .vendor
            .as_deref()
            .map(str::trim)
            .or(existing.as_ref().map(|(_, _, v, _, _)| v.trim()))
            .unwrap_or(AUTO_DISCOVERED)
            .to_string();
        let model = input
            .model
            .as_deref()
            .map(str::trim)
            .or(existing.as_ref().map(|(_, _, _, m, _)| m.trim()))
            .unwrap_or(AUTO_DISCOVERED)
            .to_string();
        let role = input
            .role
            .or(existing.as_ref().map(|(_, _, _, _, r)| *r))
            .unwrap_or(Role::Ap);
        if role == Role::Router && input.parent_device_id.is_some() {
            return Err(InventoryError::Input);
        }
        let site_id = device_site(tx, id, input.parent_device_id, input.site_id).await?;
        let version = if let Some(value) = credentials {
            Some(self.store.stage_secret_in(tx, &secret_id, &value).await?)
        } else {
            None
        };
        let ip = input.ip.to_canonical().to_string();
        if let Some(id) = id {
            Self::reset_replaced_device(tx, id, &ip, &vendor, &model, role).await?;
        }
        let query = if id.is_some() {
            "UPDATE devices SET ip = ?, site_id = ?, vendor = ?, model = ?, role = ?,
             parent_device_id = ?, secret_version = COALESCE(?, secret_version),
             poll_revision = poll_revision + 1, next_poll_at = 0 WHERE id = ?
             RETURNING id"
        } else {
            "INSERT INTO devices (ip, site_id, vendor, model, role, parent_device_id,
             secret_version, secret_id) VALUES (?, ?, ?, ?, ?, ?, ?, ?) RETURNING id"
        };
        let query = sqlx::query_scalar(query)
            .bind(ip)
            .bind(site_id)
            .bind(&vendor)
            .bind(&model)
            .bind(role)
            .bind(input.parent_device_id)
            .bind(version);
        let query = if let Some(id) = id {
            query.bind(id)
        } else {
            query.bind(secret_id)
        };
        let saved_id = query.fetch_one(&mut **tx).await?;
        if let Some((_, previous_site, _, _, Role::Ap)) = existing {
            sync_child_sites(tx, saved_id, previous_site, site_id).await?;
        }
        Ok(saved_id)
    }
}

async fn device_site(
    tx: &mut Transaction<'_, Sqlite>,
    id: Option<i64>,
    parent: Option<i64>,
    requested: Option<i64>,
) -> Result<i64, InventoryError> {
    let site =
        match (requested, id) {
            (None, Some(id)) => sqlx::query_scalar(
                "SELECT d.site_id FROM devices d LEFT JOIN devices ap ON ap.id = d.parent_device_id
             WHERE d.id = ? AND d.site_id IS NOT ap.site_id",
            )
            .bind(id)
            .fetch_optional(&mut **tx)
            .await?,
            _ => requested,
        };
    if let Some(parent) = parent {
        return sqlx::query_scalar(
            "SELECT CASE WHEN ?1 IS NULL OR ?1 IN (
                 SELECT id FROM sites WHERE trim(name) = ?2 COLLATE NOCASE
             ) THEN site_id ELSE ?1 END FROM devices WHERE id = ?3 AND role = 'ap'",
        )
        .bind(site)
        .bind(UNASSIGNED_SITE)
        .bind(parent)
        .fetch_optional(&mut **tx)
        .await?
        .ok_or(InventoryError::Conflict);
    }
    match site {
        Some(id) => Ok(id),
        None => find_or_create_site(tx, UNASSIGNED_SITE).await,
    }
}

pub(crate) async fn sync_child_sites(
    tx: &mut Transaction<'_, Sqlite>,
    ap_id: i64,
    previous_site: i64,
    site_id: i64,
) -> sqlx::Result<()> {
    sqlx::query(
        "UPDATE devices SET site_id = ?, poll_revision = poll_revision + 1
         WHERE parent_device_id = ? AND role = 'cpe' AND site_id != ?
           AND (site_id = ? OR site_id IN (
               SELECT id FROM sites WHERE trim(name) = ? COLLATE NOCASE
           ))",
    )
    .bind(site_id)
    .bind(ap_id)
    .bind(site_id)
    .bind(previous_site)
    .bind(UNASSIGNED_SITE)
    .execute(&mut **tx)
    .await?;
    Ok(())
}

/// Find a site by trimmed case-insensitive name, or create it. Runs inside
/// the caller's `BEGIN IMMEDIATE` transaction, so the check and insert are atomic.
async fn find_or_create_site(
    tx: &mut Transaction<'_, Sqlite>,
    name: &str,
) -> Result<i64, InventoryError> {
    let name = name.trim();
    if let Some(id) = sqlx::query_scalar::<_, i64>(
        "SELECT id FROM sites WHERE lower(trim(name)) = lower(trim(?)) ORDER BY id LIMIT 1",
    )
    .bind(name)
    .fetch_optional(&mut **tx)
    .await?
    {
        return Ok(id);
    }
    Ok(
        sqlx::query_scalar("INSERT INTO sites (name) VALUES (?) RETURNING id")
            .bind(name)
            .fetch_one(&mut **tx)
            .await?,
    )
}

#[derive(Serialize)]
struct Credentials<'a> {
    username: &'a str,
    password: &'a str,
}

async fn save_site(
    tx: &mut Transaction<'_, Sqlite>,
    id: Option<i64>,
    fields: SiteFields,
) -> Result<i64, InventoryError> {
    let name = fields.name.as_deref().map(str::trim);
    if (id.is_none() && name.is_none()) || name == Some("") {
        return Err(InventoryError::Input);
    }
    let query = if id.is_some() {
        "UPDATE sites SET name = COALESCE(?, name), location = COALESCE(?, location),
         latitude = COALESCE(?, latitude), longitude = COALESCE(?, longitude) WHERE id = ?
         RETURNING id"
    } else {
        "INSERT INTO sites (name, location, latitude, longitude) VALUES (?, ?, ?, ?) RETURNING id"
    };
    let query = sqlx::query_scalar(query)
        .bind(name)
        .bind(fields.location)
        .bind(fields.latitude)
        .bind(fields.longitude);
    let query = if let Some(id) = id {
        query.bind(id)
    } else {
        query
    };
    query
        .fetch_optional(&mut **tx)
        .await?
        .ok_or(InventoryError::Missing)
}
