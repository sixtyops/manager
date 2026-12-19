#[cfg(feature = "bench")]
mod access;
mod alert;
mod schedule;

use std::{
    net::{IpAddr, SocketAddr},
    sync::Arc,
    time::{Duration, Instant as MonotonicInstant},
};

use serde::Deserialize;
use serde_json::{Map, Value, json};
use tokio::{
    sync::{Mutex, Semaphore, watch},
    task::JoinSet,
    time::{Instant, sleep_until, timeout_at},
};
use zeroize::Zeroizing;

use crate::{
    auth::{self, AuthError},
    bootstrap::write_gate::SharedWritePermit,
    devices::registry::SUPPORTED_MODELS,
    queue::{
        ClaimWriter, ClockReading, Lease, LeaseRequest, Queue, QueueError,
        backup::{BackupFailure, BackupOutcome, BackupStatus},
    },
    read_contract::{Credential, ExpectedIdentity, ReadError, Role, Target},
    recovery::SecretStore,
    secrets::rotation::password_rotation_unresolved,
    tachyon::read_config,
};

use super::SnapshotError;

const READ_BUDGET: Duration = Duration::from_secs(15);
const LEASE_MS: i64 = 20_000;
const COMMIT_BUDGET: Duration = Duration::from_secs(5);
const DRAIN_BUDGET: Duration = Duration::from_secs(2);

#[derive(Debug, thiserror::Error)]
pub(super) enum Error {
    #[error(transparent)]
    Auth(#[from] AuthError),
    #[error("Device not found.")]
    DeviceMissing,
    #[error(
        "Approve the Tachyon certificate and verify device identity and credentials before backup."
    )]
    Unverified,
    #[error("Backup is busy. Retry with the same idempotency key.")]
    Busy,
    #[error("Config backup storage is unavailable.")]
    Database(#[from] sqlx::Error),
    #[error("Config backup storage is unavailable.")]
    Queue(#[from] QueueError),
    #[error("Config backup storage is unavailable.")]
    Snapshot(#[from] SnapshotError),
    #[error("Config backup result is unavailable.")]
    Result(#[from] serde_json::Error),
}

#[derive(PartialEq, sqlx::FromRow)]
struct Device {
    id: i64,
    vendor: String,
    site_id: i64,
    model: String,
    role: Role,
    poll_revision: i64,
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
    #[cfg(feature = "bench")]
    access: Option<access::Scope>,
    store: SecretStore,
    queue: Arc<Queue<ClaimWriter>>,
    workers: Arc<Semaphore>,
    tasks: Arc<Mutex<JoinSet<()>>>,
    stopping: watch::Sender<Option<Instant>>,
    utc_ms: Arc<dyn Fn() -> i64 + Send + Sync>,
    #[cfg(test)]
    alert_scan_interval: Duration,
}

impl Backups {
    pub(crate) fn new(
        store: SecretStore,
        queue: Arc<Queue<ClaimWriter>>,
        utc_ms: impl Fn() -> i64 + Send + Sync + 'static,
    ) -> Self {
        Self {
            #[cfg(feature = "bench")]
            access: access::Scope::configured(),
            store,
            queue,
            workers: Arc::new(Semaphore::new(4)),
            tasks: Arc::new(Mutex::new(JoinSet::new())),
            stopping: watch::channel(None).0,
            utc_ms: Arc::new(utc_ms),
            #[cfg(test)]
            alert_scan_interval: schedule::BACKUP_ALERT_SCAN_INTERVAL,
        }
    }

    fn clock(&self) -> ClockReading {
        ClockReading {
            utc_ms: (self.utc_ms)(),
            monotonic: MonotonicInstant::now(),
        }
    }

    pub(crate) fn stop_admission(&self, stopped_at: Instant) {
        self.stopping.send_if_modified(|deadline| {
            if deadline.is_some() {
                return false;
            }
            *deadline = Some(stopped_at + DRAIN_BUDGET);
            true
        });
        self.workers.close();
    }

    pub(crate) async fn drain(&self) {
        let mut tasks = self.tasks.lock().await;
        while let Some(result) = tasks.join_next().await {
            report_task(&result);
        }
    }

    pub(super) async fn device_id(&self, ip: IpAddr) -> Result<i64, Error> {
        sqlx::query_scalar("SELECT id FROM devices WHERE ip = ?")
            .bind(ip.to_string())
            .fetch_optional(&self.store.database)
            .await?
            .ok_or(Error::DeviceMissing)
    }

    pub(super) async fn status(&self, key: &str) -> Result<BackupStatus, Error> {
        Ok(self.queue.backup_status(key, || self.clock()).await?)
    }

    async fn claim(
        &self,
        id: i64,
        site: &str,
        key: &str,
        request: &LeaseRequest<'_>,
    ) -> Result<Option<Lease>, Error> {
        let mut stopping = self.stopping.subscribe();
        tokio::select! {
            biased;
            _ = stopping.wait_for(Option::is_some) => Err(Error::Busy),
            claim = self.queue.claim_backup(id, site, key, request, || self.clock()) => Ok(claim?),
        }
    }

    async fn select_target(
        &self,
        conn: &mut sqlx::SqliteConnection,
        ip: IpAddr,
        operation: &str,
    ) -> sqlx::Result<Option<Device>> {
        #[cfg(not(feature = "bench"))]
        let _ = operation;
        #[cfg(feature = "bench")]
        if operation
            .rsplit(':')
            .next()
            .is_some_and(|key| key.starts_with("hex-access-"))
        {
            if self
                .access
                .as_ref()
                .is_none_or(|scope| scope.address.ip() != ip)
            {
                return Ok(None);
            }
            return access::target(conn, ip).await;
        }
        target(conn, ip).await
    }

    pub(super) async fn start(
        self,
        ip: IpAddr,
        id: i64,
        actor: String,
        key: String,
        gate: SharedWritePermit,
    ) -> Result<Option<String>, Error> {
        match self.status(&key).await? {
            BackupStatus::Finished(result) => return Ok(Some(result)),
            BackupStatus::Pending => return Ok(None),
            BackupStatus::Missing | BackupStatus::Retryable => {}
        }
        let device = self
            .select_target(&mut *self.store.database.acquire().await?, ip, &key)
            .await?
            .filter(|device| device.id == id)
            .ok_or(Error::Unverified)?;
        let worker = Arc::clone(&self.workers)
            .try_acquire_owned()
            .map_err(|_| Error::Busy)?;
        let owner = auth::request_id()?;
        let now = self.clock();
        let request = LeaseRequest::new(&owner, now, now.utc_ms + LEASE_MS)?;
        let lease = match self
            .claim(id, &device.site_id.to_string(), &key, &request)
            .await
        {
            Ok(Some(lease)) => lease,
            Ok(None) | Err(Error::Queue(QueueError::Commit(_))) => {
                return match self.status(&key).await? {
                    BackupStatus::Finished(result) => Ok(Some(result)),
                    BackupStatus::Pending => Ok(None),
                    BackupStatus::Missing | BackupStatus::Retryable => Err(Error::Busy),
                };
            }
            Err(error) => return Err(error),
        };

        let now = MonotonicInstant::now();
        let deadline = Instant::from_std(now + lease.remaining_budget(now));
        let read_deadline = (Instant::now() + READ_BUDGET).min(deadline - COMMIT_BUDGET);
        let mut stopping = self.stopping.subscribe();
        let tracker = Arc::clone(&self.tasks);
        let mut tasks = tracker.lock().await;
        while let Some(result) = tasks.try_join_next() {
            report_task(&result);
        }
        tasks.spawn(async move {
            let _gate = gate;
            let _worker = worker;
            let result = timeout_at(deadline, async {
                let export = tokio::select! {
                    biased;
                    _ = stopping.wait_for(Option::is_some) => None,
                    result = timeout_at(read_deadline, self.read(ip, &device, read_deadline, &key)) =>
                        Some(result.unwrap_or(Err(BackupFailure::Deadline))),
                };
                let Some(export) = export else {
                    return Ok(false);
                };
                self.complete(&lease, ip, &device, &actor, &key, export)
                    .await
            })
            .await;
            if !matches!(result, Ok(Ok(true))) {
                tracing::warn!(
                    device_id = id,
                    job_id = lease.job_id(),
                    "backup.completion_unconfirmed"
                );
            }
        });
        Ok(None)
    }

    async fn read(
        &self,
        ip: IpAddr,
        device: &Device,
        deadline: Instant,
        key: &str,
    ) -> Result<Map<String, Value>, BackupFailure> {
        let bytes = self
            .store
            .secret_for_poll(&device.secret_id, device.secret_version, false)
            .await
            .map_err(|_| BackupFailure::ReadFailed)?;
        let login: Login = serde_json::from_slice(&bytes).map_err(|_| BackupFailure::ReadFailed)?;
        let mut conn = self
            .store
            .database
            .acquire()
            .await
            .map_err(|_| BackupFailure::ReadFailed)?;
        if self
            .select_target(&mut conn, ip, key)
            .await
            .map_err(|_| BackupFailure::ReadFailed)?
            .as_ref()
            != Some(device)
        {
            return Err(BackupFailure::DeviceChanged);
        }
        drop(conn);
        let expected = ExpectedIdentity {
            model: device.model.clone(),
            role: device.role,
            verified_serial: Some(device.verified_serial.clone()),
        };
        let approved_pin = device
            .pinned_fingerprint
            .as_slice()
            .try_into()
            .map_err(|_| BackupFailure::DeviceChanged)?;
        let target = Target {
            address: SocketAddr::new(ip, 443),
            approved_pin: Some(approved_pin),
            expected: &expected,
            deadline,
        };
        let credential = Credential {
            username: &login.username,
            password: &login.password,
        };
        let result = match device.vendor.to_ascii_lowercase().as_str() {
            #[cfg(feature = "bench")]
            "mikrotik" => {
                return self
                    .access
                    .as_ref()
                    .ok_or(BackupFailure::DeviceChanged)?
                    .read(target, &credential)
                    .await;
            }
            "tachyon" => {
                return read_config(target, &credential)
                    .await
                    .map_err(|error| map_read_error(&error));
            }
            "cambium" => crate::cambium::poll(target, &credential)
                .await
                .map_err(|_| BackupFailure::ReadFailed)?
                .native_export
                .map(|bytes| bytes.to_vec()),
            "ubiquiti" => match crate::ubiquiti::poll(target, &credential).await {
                Ok(crate::ubiquiti::WaveReadOutcome::Verified { native_export, .. }) => {
                    Some(native_export)
                }
                Ok(crate::ubiquiti::WaveReadOutcome::TrustPending(_)) => None,
                Err(_) => return Err(BackupFailure::ReadFailed),
            },
            _ => return Err(BackupFailure::ReadFailed),
        }
        .ok_or(BackupFailure::ReadFailed)?;
        super::native_export(&device.vendor, &result).map_err(|_| BackupFailure::InvalidExport)
    }

    async fn complete(
        &self,
        lease: &Lease,
        ip: IpAddr,
        device: &Device,
        actor: &str,
        key: &str,
        export: Result<Map<String, Value>, BackupFailure>,
    ) -> Result<bool, Error> {
        let commit = async {
            let confirmed = match self.finish(lease, ip, device, actor, key, export).await {
                Ok(()) => true,
                Err(Error::Queue(QueueError::Commit(_))) => {
                    matches!(self.status(key).await?, BackupStatus::Finished(_))
                }
                Err(error) => return Err(error),
            };
            if confirmed {
                self.queue.forget_backup(lease).await;
            }
            Ok(confirmed)
        };
        tokio::pin!(commit);
        let mut stopping = self.stopping.subscribe();
        let deadline = tokio::select! {
            biased;
            Ok(deadline) = stopping.wait_for(Option::is_some) => *deadline,
            result = &mut commit => return result,
        };
        let Some(deadline) = deadline else {
            return Ok(false);
        };
        tokio::select! {
            biased;
            () = sleep_until(deadline) => Ok(false),
            result = &mut commit => result,
        }
    }

    async fn finish(
        &self,
        lease: &Lease,
        ip: IpAddr,
        device: &Device,
        actor: &str,
        key: &str,
        export: Result<Map<String, Value>, BackupFailure>,
    ) -> Result<(), Error> {
        let _write = self.store.writes.lock().await;
        let mut tx = self.store.database.begin_with("BEGIN IMMEDIATE").await?;
        let export = if self.select_target(&mut tx, ip, key).await?.as_ref() == Some(device) {
            export
        } else {
            Err(BackupFailure::DeviceChanged)
        };
        let outcome = match export {
            Ok(export) => {
                let at = self.clock().utc_ms;
                let saved = match device.vendor.as_str() {
                    #[cfg(feature = "bench")]
                    "mikrotik" => access::save(&self.store, &mut tx, device.id, at, export).await,
                    _ => {
                        self.store
                            .save_config_snapshot(&mut tx, device.id, at, export)
                            .await
                    }
                };
                match saved {
                    Ok(decision) => BackupOutcome::Saved(decision),
                    Err(SnapshotError::Unsupported) => BackupOutcome::Failed {
                        code: BackupFailure::InvalidExport,
                    },
                    Err(error) => return Err(error.into()),
                }
            }
            Err(code) => BackupOutcome::Failed { code },
        };
        self.queue
            .finish_backup(&mut tx, lease, &outcome, self.clock())
            .await?;
        let action = match &outcome {
            BackupOutcome::Saved(_) => "backup.saved",
            BackupOutcome::Failed { .. } => {
                if device.role != Role::Router {
                    alert::record_failure(&mut tx, device.id).await?;
                }
                "backup.failed"
            }
        };
        sqlx::query(
            "INSERT INTO audit_events (actor, request_id, action, target, detail_json)
                     VALUES (?, ?, ?, ?, ?)",
        )
        .bind(actor)
        .bind(key)
        .bind(action)
        .bind(device.id.to_string())
        .bind(
            json!({"result": "result", "write_performed": false, "outcome": outcome.state()})
                .to_string(),
        )
        .execute(&mut *tx)
        .await?;
        tx.commit().await.map_err(QueueError::Commit)?;
        match outcome {
            BackupOutcome::Saved(decision) => tracing::info!(
                device_id = device.id,
                snapshot_id = decision.id,
                deduplicated = !decision.changed,
                "backup.saved"
            ),
            BackupOutcome::Failed { code } => {
                let code = match code {
                    BackupFailure::ReadFailed => "read_failed",
                    BackupFailure::Deadline => "deadline",
                    BackupFailure::DeviceChanged => "device_changed",
                    BackupFailure::InvalidExport => "invalid_export",
                };
                tracing::info!(device_id = device.id, code, "backup.failed");
            }
        }
        Ok(())
    }
}

fn report_task(result: &Result<(), tokio::task::JoinError>) {
    if result.is_err() {
        tracing::error!("backup.worker_failed");
    }
}

/// Backup eligibility generated from the model registry: one clause per
/// `supports_backup` model and its roles. `column` prefixes each device
/// column, for example `"d."`. Register a model there; do not edit this.
fn backup_eligibility(column: &str) -> String {
    let clauses: Vec<String> = SUPPORTED_MODELS
        .iter()
        .filter(|spec| spec.supports_backup)
        .map(|spec| {
            let roles: Vec<String> = spec
                .roles
                .iter()
                .map(|role| format!("'{}'", role.key()))
                .collect();
            format!(
                "({column}vendor = '{}' COLLATE NOCASE AND {column}model = '{}' COLLATE NOCASE AND {column}role IN ({}))",
                spec.vendor.as_str(),
                spec.model,
                roles.join(", "),
            )
        })
        .collect();
    if clauses.is_empty() {
        return "0".to_owned();
    }
    format!("({})", clauses.join(" OR "))
}

/// Wrap `before` and `after` around the generated backup eligibility filter.
/// Callers pass literals and the filter comes from registry constants, so the
/// string holds no external input.
fn backup_sql(before: &str, column: &str, after: &str) -> sqlx::AssertSqlSafe<String> {
    sqlx::AssertSqlSafe(format!("{before}{}{after}", backup_eligibility(column)))
}

async fn target(conn: &mut sqlx::SqliteConnection, ip: IpAddr) -> sqlx::Result<Option<Device>> {
    sqlx::query_as(backup_sql(
        "SELECT id, vendor, site_id, model, role, poll_revision, secret_id, secret_version,
                verified_serial, pinned_fingerprint
         FROM devices JOIN secret_versions USING (secret_id)
         WHERE ip = ? AND ",
        "",
        concat!(
            " AND pending_fingerprint IS NULL
           AND pinned_fingerprint IS NOT NULL AND length(verified_serial) > 0
           AND version = secret_version AND state = 'verified' AND NOT ",
            password_rotation_unresolved!("devices.id"),
        ),
    ))
    .bind(ip.to_string())
    .fetch_optional(conn)
    .await
}

fn map_read_error(error: &ReadError) -> BackupFailure {
    match error {
        ReadError::Deadline => BackupFailure::Deadline,
        ReadError::InvalidResponse | ReadError::ResponseTooLarge => BackupFailure::InvalidExport,
        _ => BackupFailure::ReadFailed,
    }
}

#[cfg(test)]
mod tests;
