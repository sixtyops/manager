mod poll;
mod realtime;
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
    recovery::{SecretStore, StoreError},
};

pub(crate) use poll::{PollCommitError, PollDevice, PollResult};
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
    id: i64,
    #[serde(flatten)]
    #[sqlx(flatten)]
    fields: SiteFields,
}

#[derive(Deserialize, Eq, PartialEq, Serialize, sqlx::Type)]
#[serde(rename_all = "lowercase")]
#[sqlx(rename_all = "lowercase")]
enum Role {
    Ap,
    Cpe,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct DeviceInput {
    ip: IpAddr,
    site_id: i64,
    vendor: String,
    model: String,
    role: Role,
    parent_device_id: Option<i64>,
    username: Option<Zeroizing<String>>,
    password: Option<Zeroizing<String>>,
}

#[derive(Serialize, sqlx::FromRow)]
struct Device {
    id: i64,
    ip: String,
    site_id: i64,
    vendor: String,
    model: String,
    role: Role,
    parent_device_id: Option<i64>,
    status: status::Status,
    last_seen_at: Option<i64>,
    last_seen: Option<String>,
    verified_serial: Option<String>,
    firmware_version: Option<String>,
    last_error: Option<String>,
    pending_fingerprint: Option<String>,
}

enum Change {
    SaveSite(Option<i64>, SiteFields),
    SaveDevice(Option<i64>, DeviceInput),
    RegisterAp(DeviceInput, Option<crate::read_contract::Fingerprint>),
    DeleteSite(i64),
    DeleteDevice(i64),
}

#[derive(Clone)]
pub(crate) struct Inventory {
    store: SecretStore,
    revision: watch::Sender<()>,
    subscribers: std::sync::Arc<tokio::sync::Semaphore>,
}

impl Inventory {
    pub(crate) fn new(store: SecretStore) -> Self {
        Self {
            store,
            revision: watch::channel(()).0,
            subscribers: std::sync::Arc::new(tokio::sync::Semaphore::new(MAX_SUBSCRIBERS as usize)),
        }
    }

    pub(super) async fn drain_subscribers(&self) {
        let _all_permits = self.subscribers.acquire_many(MAX_SUBSCRIBERS).await;
    }

    async fn sites(&self, limit: i64, offset: i64) -> Result<Vec<Site>, InventoryError> {
        Ok(sqlx::query_as("SELECT id, name, location, latitude, longitude FROM sites ORDER BY id LIMIT ? OFFSET ?")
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
            "SELECT * FROM inventory_device_state
             WHERE role = ? AND (? IS NULL OR site_id = ?) ORDER BY id LIMIT ? OFFSET ?",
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
            Change::SaveDevice(id, input) => (
                self.save_device(&mut tx, id, input).await?,
                if id.is_some() {
                    "device.updated"
                } else {
                    "device.created"
                },
            ),
            Change::RegisterAp(input, pin) => {
                let id = self.save_device(&mut tx, None, input).await?;
                if let Some(pin) = pin {
                    let admin = actor.admin_name().ok_or(InventoryError::Forbidden)?;
                    Self::set_poll_pin(&mut tx, id, &pin, admin).await?;
                    actor.record(&mut tx, "device.pin_approved", id).await?;
                }
                (id, "device.created")
            }
            Change::DeleteSite(id) | Change::DeleteDevice(id) => {
                let (query, action) = if matches!(change, Change::DeleteSite(_)) {
                    ("DELETE FROM sites WHERE id = ?", "site.deleted")
                } else {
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
        let secret_id: String = if let Some(id) = id {
            sqlx::query_scalar("SELECT secret_id FROM devices WHERE id = ?")
                .bind(id)
                .fetch_optional(&mut **tx)
                .await?
                .ok_or(InventoryError::Missing)?
        } else {
            sqlx::query_scalar("SELECT 'inventory.' || lower(hex(randomblob(16)))")
                .fetch_one(&mut **tx)
                .await?
        };
        let version = if let Some(value) = credentials {
            Some(self.store.stage_secret_in(tx, &secret_id, &value).await?)
        } else {
            None
        };
        let query = if id.is_some() {
            "UPDATE devices SET ip = ?1, site_id = ?2, vendor = ?3, model = ?4, role = ?5,
             parent_device_id = ?6, secret_version = COALESCE(?7, secret_version),
             poll_revision = poll_revision + 1, next_poll_at = 0,
             pinned_fingerprint = CASE WHEN ip = ?1 AND vendor = ?3 AND model = ?4 AND role = ?5
                                       THEN pinned_fingerprint END,
             pending_fingerprint = CASE WHEN ip = ?1 AND vendor = ?3 AND model = ?4 AND role = ?5
                                        THEN pending_fingerprint END,
             pin_approved_by = CASE WHEN ip = ?1 AND vendor = ?3 AND model = ?4 AND role = ?5
                                    THEN pin_approved_by END,
             pin_approved_at = CASE WHEN ip = ?1 AND vendor = ?3 AND model = ?4 AND role = ?5
                                    THEN pin_approved_at END WHERE id = ?8
             RETURNING id"
        } else {
            "INSERT INTO devices (ip, site_id, vendor, model, role, parent_device_id,
             secret_version, secret_id) VALUES (?, ?, ?, ?, ?, ?, ?, ?) RETURNING id"
        };
        let query = sqlx::query_scalar(query)
            .bind(input.ip.to_canonical().to_string())
            .bind(input.site_id)
            .bind(input.vendor.trim())
            .bind(input.model.trim())
            .bind(input.role)
            .bind(input.parent_device_id)
            .bind(version);
        let query = if let Some(id) = id {
            query.bind(id)
        } else {
            query.bind(secret_id)
        };
        Ok(query.fetch_one(&mut **tx).await?)
    }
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
