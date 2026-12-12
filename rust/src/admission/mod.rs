use std::{
    sync::Arc,
    time::{Duration, Instant},
};

use axum::{
    Extension, Json, Router,
    extract::{Path, State},
    http::{HeaderMap, StatusCode},
    response::{IntoResponse, Response},
    routing::get,
};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};
use sha2::{Digest, Sha256};
use sqlx::{SqliteConnection, SqlitePool, sqlite::SqlitePoolOptions};
use tokio::sync::watch;

pub(crate) mod audit;
mod events;
mod failure_hold;
pub(crate) use events::active_job;
pub(crate) use failure_hold::admin_router as failure_hold_router;

use self::audit::Outcome;
use crate::{
    auth::{self, AuthError, InventoryActor},
    queue::{ClaimAudit, ClaimEvent, ClockReading, Queue, QueueError},
    stop,
};

#[derive(Clone)]
pub(crate) struct Service {
    queue: Arc<Queue<ClaimWriter>>,
    pub(crate) job_revision: watch::Sender<()>,
}

/// Writes the Manager audit entry in the lease claim transaction.
pub struct ClaimWriter;

impl ClaimAudit for ClaimWriter {
    async fn record_claim(
        &self,
        conn: &mut SqliteConnection,
        event: ClaimEvent<'_>,
    ) -> sqlx::Result<()> {
        audit::record(
            conn,
            "manager",
            &format!("lease-{}-{}", event.job_id, event.generation),
            "lease.claimed",
            Some(event.job_id),
            Outcome::Accepted,
        )
        .await
    }
}

pub(crate) fn clock() -> ClockReading {
    ClockReading {
        utc_ms: jiff::Timestamp::now().as_millisecond(),
        monotonic: Instant::now(),
    }
}

impl Service {
    pub(crate) async fn open(database: &SqlitePool) -> Result<Self, QueueError> {
        let options = database
            .connect_options()
            .as_ref()
            .clone()
            .busy_timeout(Duration::from_secs(5));
        let pool = SqlitePoolOptions::new()
            .max_connections(2)
            .connect_with(options)
            .await?;
        let queue = Arc::new(Queue::new(pool.clone(), ClaimWriter, clock).await?);
        Ok(Self {
            queue,
            job_revision: watch::channel(()).0,
        })
    }

    pub(crate) fn queue(&self) -> &Arc<Queue<ClaimWriter>> {
        &self.queue
    }

    pub(crate) fn pool(&self) -> &SqlitePool {
        self.queue.pool()
    }
}

#[derive(Deserialize, Serialize)]
#[serde(untagged)]
enum Id {
    Number(i64),
    Text(String),
}

impl Id {
    fn normalize(&mut self) -> Result<(), AuthError> {
        if let Self::Number(id) = self {
            *self = Self::Text(id.to_string());
        }
        match self {
            Self::Text(text) if !text.trim().is_empty() && text.len() <= 128 => Ok(()),
            _ => Err(AuthError::Input),
        }
    }

    fn numeric(&self) -> Option<i64> {
        match self {
            Self::Number(value) => Some(*value),
            Self::Text(value) => value.parse().ok(),
        }
    }
}

#[derive(Deserialize, Serialize)]
#[serde(untagged, deny_unknown_fields)]
enum Intent {
    Device {
        device_id: Id,
        changes: Map<String, Value>,
    },
    Site {
        site_id: Id,
        stages: Vec<String>,
    },
}

impl Intent {
    fn normalize(&mut self) -> Result<String, AuthError> {
        match self {
            Self::Device { device_id, changes } if !changes.is_empty() => device_id.normalize()?,
            Self::Site { site_id, stages }
                if !stages.is_empty()
                    && stages
                        .iter()
                        .all(|stage| matches!(stage.as_str(), "ap" | "cpe" | "site" | "fleet")) =>
            {
                site_id.normalize()?;
            }
            _ => return Err(AuthError::Input),
        }
        let mut value = serde_json::to_value(self).map_err(|_| AuthError::Input)?;
        value.sort_all_objects();
        Ok(value.to_string())
    }

    async fn targets(&self, conn: &mut SqliteConnection) -> sqlx::Result<(String, String)> {
        let (site, ids) = match self {
            Self::Device { device_id, .. } => sqlx::query_as(
                "SELECT CAST(site_id AS TEXT), json_array(id) FROM devices WHERE id = ?",
            )
            .bind(device_id.numeric())
            .fetch_optional(conn)
            .await?
            .unwrap_or_else(|| (String::new(), "[]".into())),
            Self::Site { site_id, stages } => {
                let includes = |role: &str| stages.iter().any(|stage| stage == role);
                let all = includes("site") || includes("fleet");
                let ids = sqlx::query_scalar(
                    "SELECT json_group_array(id) FROM (
                        SELECT id FROM devices WHERE site_id = ?
                        AND (? OR (role = 'ap' AND ?) OR (role = 'cpe' AND ?)) ORDER BY id
                     )",
                )
                .bind(site_id.numeric())
                .bind(all)
                .bind(includes("ap"))
                .bind(includes("cpe"))
                .fetch_one(conn)
                .await?;
                (
                    site_id
                        .numeric()
                        .map_or_else(String::new, |id| id.to_string()),
                    ids,
                )
            }
        };
        Ok((site, ids))
    }
}

#[derive(Debug, thiserror::Error)]
enum Error {
    #[error(transparent)]
    Auth(#[from] AuthError),
    #[error("This action requires an administrator or operator.")]
    Forbidden,
    #[error("Configuration writes are stopped.")]
    Stopped,
    #[error("This key already identifies a different job.")]
    Conflict,
    #[error("The configuration job does not exist.")]
    Missing,
    #[error("The configuration queue is unavailable.")]
    Queue(#[from] QueueError),
}

impl From<sqlx::Error> for Error {
    fn from(error: sqlx::Error) -> Self {
        Self::Auth(error.into())
    }
}

impl IntoResponse for Error {
    fn into_response(self) -> Response {
        let status = match self {
            Self::Auth(error) => return error.into_response(),
            Self::Forbidden => StatusCode::FORBIDDEN,
            Self::Stopped | Self::Conflict => StatusCode::CONFLICT,
            Self::Missing => StatusCode::NOT_FOUND,
            Self::Queue(_) => StatusCode::SERVICE_UNAVAILABLE,
        };
        (status, Json(json!({"detail": self.to_string()}))).into_response()
    }
}

pub(crate) fn key(headers: &HeaderMap) -> Result<Option<Vec<u8>>, AuthError> {
    let mut values = headers.get_all("idempotency-key").iter();
    let Some(key) = values.next() else {
        return Ok(None);
    };
    let key = key.to_str().map_err(|_| AuthError::Input)?;
    if key.trim().is_empty() || key.len() > 256 || values.next().is_some() {
        return Err(AuthError::Input);
    }
    Ok(Some(Sha256::digest(key).to_vec()))
}

pub(crate) async fn lookup(
    conn: &mut SqliteConnection,
    actor_id: i64,
    key: &[u8],
) -> sqlx::Result<Option<(i64, Vec<u8>)>> {
    sqlx::query_as("SELECT job_id, intent_digest FROM config_job_admission WHERE actor_id = ? AND key_digest = ?")
        .bind(actor_id).bind(key).fetch_optional(conn).await
}

async fn admit(
    State(service): State<Service>,
    Extension(actor): Extension<InventoryActor>,
    headers: HeaderMap,
    Json(mut intent): Json<Intent>,
) -> Result<impl IntoResponse, Error> {
    if !actor.can_write() {
        return Err(Error::Forbidden);
    }
    let (actor_id, username) = actor.identity();
    let key = key(&headers)?;
    let intent_json = intent.normalize()?;
    let digest = Sha256::digest(intent_json.as_bytes()).to_vec();
    let mut digest_hex = String::with_capacity(digest.len() * 2);
    for byte in &digest {
        use std::fmt::Write as _;
        let _ = write!(&mut digest_hex, "{byte:02x}");
    }
    let request_id = auth::request_id()?;
    let mut tx = service.pool().begin_with("BEGIN IMMEDIATE").await?;
    if stop::stopped(&mut tx).await? {
        for outcome in [Outcome::Refused, Outcome::NoWrite] {
            audit::record(&mut tx, username, &request_id, "write", None, outcome).await?;
        }
        let target = match &intent {
            Intent::Device { device_id, .. } => Some(match device_id {
                Id::Number(value) => value.to_string(),
                Id::Text(value) => value.clone(),
            }),
            Intent::Site { site_id, .. } => Some(match site_id {
                Id::Number(value) => value.to_string(),
                Id::Text(value) => value.clone(),
            }),
        };
        if let Some(target) = target {
            sqlx::query("UPDATE audit_events SET detail_json = json_set(detail_json, '$.target_device_id', ?) WHERE request_id = ? AND action = 'write'")
                .bind(target).bind(&request_id).execute(&mut *tx).await?;
        }
        tx.commit().await?;
        return Err(Error::Stopped);
    }
    let (id, inserted) = if let Some(key) = &key
        && let Some((id, prior)) = lookup(&mut tx, actor_id, key).await?
    {
        if prior != digest {
            return Err(Error::Conflict);
        }
        (id, false)
    } else {
        let (site_id, targets) = intent.targets(&mut tx).await?;
        let id =
            Queue::<ClaimWriter>::insert_admitted(&mut tx, &request_id, &site_id, clock().utc_ms)
                .await?;
        sqlx::query(
            "INSERT INTO config_job_admission
             (job_id, actor_id, actor, request_id, key_digest, intent_digest, intent_json, target_ids)
             VALUES (?, ?, ?, ?, ?, ?, ?, ?)",
        ).bind(id).bind(actor_id).bind(username).bind(&request_id).bind(key).bind(digest)
            .bind(intent_json).bind(targets)
            .execute(&mut *tx).await?;
        audit::record(
            &mut tx,
            username,
            &request_id,
            "write",
            Some(id),
            Outcome::Accepted,
        )
        .await?;
        (id, true)
    };
    tx.commit().await?;
    if inserted {
        service.job_revision.send_replace(());
    }
    Ok((
        StatusCode::ACCEPTED,
        Json(json!({"job_id": id, "plan_digest": digest_hex})),
    ))
}

async fn by_id(
    State(service): State<Service>,
    Extension(actor): Extension<InventoryActor>,
    Path(id): Path<i64>,
) -> Result<Json<Value>, Error> {
    if !actor.can_write() {
        return Err(Error::Forbidden);
    }
    crate::executor::status(service.pool(), id)
        .await?
        .ok_or(Error::Missing)
}

async fn by_key(
    State(service): State<Service>,
    Extension(actor): Extension<InventoryActor>,
    headers: HeaderMap,
) -> Result<Json<Value>, Error> {
    if !actor.can_write() {
        return Err(Error::Forbidden);
    }
    let key = key(&headers)?.ok_or(AuthError::Input)?;
    let mut conn = service.pool().acquire().await?;
    let (id, _) = lookup(&mut conn, actor.identity().0, &key)
        .await?
        .ok_or(Error::Missing)?;
    drop(conn);
    crate::executor::status(service.pool(), id)
        .await?
        .ok_or(Error::Missing)
}

pub(crate) fn router(service: Service) -> Router {
    Router::new()
        .route("/api/config-jobs", get(by_key).post(admit))
        .route("/api/config-jobs/{id}", get(by_id))
        .with_state(service)
}

#[cfg(test)]
mod tests;
