use std::{
    net::{IpAddr, SocketAddr},
    sync::Arc,
    time::{Duration, Instant},
};

use jiff::Timestamp;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use sqlx::SqliteConnection;
use tokio::{sync::Semaphore, time::timeout_at};
use zeroize::Zeroizing;

use crate::{
    auth::{AuthError, InventoryActor},
    queue::{ClockReading, Lease, LeaseRequest, Queue, QueueError, SqliteClaimAudit},
    read_contract::{Credential, ExpectedIdentity, ReadError, Target},
    recovery::SecretStore,
    tachyon::read_config,
};

use super::{Decision, SnapshotError};

#[derive(Debug, thiserror::Error)]
pub(super) enum Error {
    #[error("Device not found")]
    Missing,
    #[error("Tachyon backup requires a verified certificate, serial, and credential.")]
    Unverified,
    #[error("Another job owns the site. Retry this operation.")]
    Busy,
    #[error("Config backup is unavailable.")]
    Queue(#[from] QueueError),
    #[error("Config backup storage is unavailable.")]
    Database(#[from] sqlx::Error),
    #[error("Config backup storage is unavailable.")]
    Snapshot(#[from] SnapshotError),
    #[error("Config backup returned an invalid result.")]
    Result,
    #[error("Config backup could not encode a result.")]
    Encode(#[from] serde_json::Error),
    #[error(transparent)]
    Auth(#[from] AuthError),
}

#[derive(Serialize, Deserialize)]
#[serde(tag = "state", rename_all = "snake_case")]
pub(super) enum Outcome {
    Saved(Decision),
    Failed { code: Failure },
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(super) enum Failure {
    ReadFailed,
    Deadline,
    DeviceChanged,
    InvalidExport,
}

impl Outcome {
    pub(super) fn parse(value: &str) -> Option<Self> {
        let result = serde_json::from_str(value).ok()?;
        if let Self::Saved(decision) = &result
            && (decision.id <= 0
                || decision.config_hash.len() != 64
                || !decision
                    .config_hash
                    .bytes()
                    .all(|byte| byte.is_ascii_hexdigit()))
        {
            return None;
        }
        Some(result)
    }

    pub(super) fn state(&self) -> &'static str {
        match self {
            Self::Saved(_) => "done",
            Self::Failed { .. } => "failed",
        }
    }
}

#[derive(PartialEq, sqlx::FromRow)]
struct Device {
    id: i64,
    site_id: i64,
    model: String,
    role: String,
    secret_id: String,
    secret_version: i64,
    verified_serial: String,
    pinned_fingerprint: Vec<u8>,
}

#[derive(Deserialize)]
struct Login {
    username: Zeroizing<String>,
    password: Zeroizing<String>,
}

#[derive(Clone)]
pub(crate) struct Backups {
    pub(super) store: SecretStore,
    queue: Arc<Queue<SqliteClaimAudit>>,
    workers: Arc<Semaphore>,
    trust_available: bool,
}

fn clock() -> ClockReading {
    ClockReading {
        utc_ms: Timestamp::now().as_millisecond(),
        monotonic: Instant::now(),
    }
}

impl Backups {
    pub(crate) async fn open(store: SecretStore) -> Result<Self, QueueError> {
        let trust_available = sqlx::query_scalar(
            "SELECT count(*) = 2 FROM pragma_table_info('devices')
             WHERE name IN ('pinned_fingerprint', 'verified_serial')",
        )
        .fetch_one(&store.database)
        .await?;
        let queue = Arc::new(Queue::new(store.database.clone(), SqliteClaimAudit, clock).await?);
        Ok(Self {
            store,
            queue,
            workers: Arc::new(Semaphore::new(4)),
            trust_available,
        })
    }

    async fn target(&self, conn: &mut SqliteConnection, ip: &str) -> sqlx::Result<Option<Device>> {
        if !self.trust_available {
            return Ok(None);
        }
        sqlx::query_as(
            "SELECT id, site_id, model, role, secret_id, secret_version,
                    verified_serial, pinned_fingerprint
             FROM devices JOIN secret_versions USING (secret_id)
             WHERE ip = ? AND lower(vendor) = 'tachyon' AND pending_fingerprint IS NULL
               AND pinned_fingerprint IS NOT NULL AND length(verified_serial) > 0
               AND version = secret_version AND state = 'verified'",
        )
        .bind(ip)
        .fetch_optional(conn)
        .await
    }

    pub(super) async fn key(
        &self,
        ip: &str,
        actor: &InventoryActor,
        operation: &str,
    ) -> Result<String, Error> {
        let id: i64 = sqlx::query_scalar("SELECT id FROM devices WHERE ip = ?")
            .bind(ip)
            .fetch_optional(&self.store.database)
            .await?
            .ok_or(Error::Missing)?;
        Ok(format!("backup:{id}:{}:{operation}", actor.id()))
    }

    pub(super) async fn status(&self, key: &str) -> Result<Option<Option<Outcome>>, Error> {
        self.queue
            .backup_result(key)
            .await?
            .map(|result| {
                result
                    .map(|value| Outcome::parse(&value).ok_or(Error::Result))
                    .transpose()
            })
            .transpose()
    }

    pub(super) async fn run(
        &self,
        ip: IpAddr,
        actor: &InventoryActor,
        operation: &str,
        key: &str,
    ) -> Result<Option<Outcome>, Error> {
        if let Some(Some(result)) = self.status(key).await? {
            return Ok(Some(result));
        }
        let address = ip.to_string();
        let device = {
            let mut conn = self.store.database.acquire().await?;
            self.target(&mut conn, &address)
                .await?
                .ok_or(Error::Unverified)?
        };
        if *key != format!("backup:{}:{}:{operation}", device.id, actor.id()) {
            return Err(Error::Missing);
        }
        let _worker = self.workers.try_acquire().map_err(|_| Error::Busy)?;
        let now = clock();
        let owner: String = sqlx::query_scalar("SELECT lower(hex(randomblob(16)))")
            .fetch_one(&self.store.database)
            .await?;
        let request = LeaseRequest::new(&owner, now, now.utc_ms + 12_000)?;
        let lease = self
            .queue
            .claim_backup(device.id, &device.site_id.to_string(), key, &request, clock)
            .await;
        let Some(lease) = (match lease {
            Ok(lease) => lease,
            Err(QueueError::Commit(_)) => return self.status(key).await?.ok_or(Error::Busy),
            Err(error) => return Err(error.into()),
        }) else {
            return self.status(key).await?.ok_or(Error::Busy);
        };

        let budget = lease
            .remaining_budget(Instant::now())
            .saturating_sub(Duration::from_secs(2));
        let deadline = tokio::time::Instant::now() + budget;
        let export = if budget.is_zero() {
            Err(Failure::Deadline)
        } else {
            timeout_at(deadline, self.read(ip, &device, deadline))
                .await
                .unwrap_or(Err(Failure::Deadline))
        };
        match self
            .finish(&lease, &address, &device, actor, operation, export)
            .await
        {
            Ok(outcome) => Ok(Some(outcome)),
            Err(Error::Queue(QueueError::Commit(_))) => self.status(key).await?.ok_or(Error::Busy),
            Err(error) => Err(error),
        }
    }

    async fn finish(
        &self,
        lease: &Lease,
        address: &str,
        device: &Device,
        actor: &InventoryActor,
        operation: &str,
        export: Result<Map<String, Value>, Failure>,
    ) -> Result<Outcome, Error> {
        let _write = self.store.writes.lock().await;
        let mut tx = self.store.database.begin_with("BEGIN IMMEDIATE").await?;
        let export = if self.target(&mut tx, address).await?.as_ref() == Some(device) {
            export
        } else {
            Err(Failure::DeviceChanged)
        };
        let outcome = match export {
            Ok(export) => match self
                .store
                .save_config_snapshot(&mut tx, device.id, clock().utc_ms, export)
                .await
            {
                Ok(decision) => Outcome::Saved(decision),
                Err(SnapshotError::Unsupported) => Outcome::Failed {
                    code: Failure::InvalidExport,
                },
                Err(error) => return Err(error.into()),
            },
            Err(code) => Outcome::Failed { code },
        };
        let event = match &outcome {
            Outcome::Saved(_) => "backup.saved",
            Outcome::Failed { .. } => "backup.failed",
        };
        actor
            .record_backup(&mut tx, event, device.id, operation)
            .await?;
        let result = serde_json::to_string(&outcome)?;
        self.queue
            .finish_backup(
                &mut tx,
                lease,
                &result,
                matches!(outcome, Outcome::Saved(_)),
                clock(),
            )
            .await?;
        tx.commit().await.map_err(QueueError::Commit)?;
        match &outcome {
            Outcome::Saved(decision) => tracing::info!(
                device_id = device.id,
                snapshot_id = decision.id,
                deduplicated = !decision.changed,
                "backup.saved"
            ),
            Outcome::Failed { code } => {
                tracing::info!(device_id = device.id, ?code, "backup.failed");
            }
        }
        Ok(outcome)
    }

    async fn read(
        &self,
        ip: IpAddr,
        device: &Device,
        deadline: tokio::time::Instant,
    ) -> Result<Map<String, Value>, Failure> {
        let (version, bytes) = self
            .store
            .device_secret_version(&device.secret_id, None)
            .await
            .map_err(|_| Failure::ReadFailed)?;
        if version != device.secret_version {
            return Err(Failure::DeviceChanged);
        }
        let login: Login = serde_json::from_slice(&bytes).map_err(|_| Failure::ReadFailed)?;
        let expected = ExpectedIdentity {
            model: device.model.clone(),
            role: if device.role == "ap" {
                crate::read_contract::Role::Ap
            } else {
                crate::read_contract::Role::Cpe
            },
            verified_serial: Some(device.verified_serial.clone()),
        };
        let approved_pin = device
            .pinned_fingerprint
            .as_slice()
            .try_into()
            .map_err(|_| Failure::ReadFailed)?;
        read_config(
            Target {
                address: SocketAddr::new(ip, 443),
                approved_pin: Some(approved_pin),
                expected: &expected,
                deadline,
            },
            &Credential {
                username: &login.username,
                password: &login.password,
            },
        )
        .await
        .map_err(|error| match error {
            ReadError::Deadline => Failure::Deadline,
            _ => Failure::ReadFailed,
        })
    }
}

#[cfg(test)]
#[path = "poll_tests.rs"]
mod tests;
