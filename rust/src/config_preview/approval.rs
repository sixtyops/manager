use std::collections::BTreeMap;

use axum::{
    Extension, Json,
    extract::{State, rejection::JsonRejection},
    http::{HeaderMap, StatusCode},
    response::{IntoResponse, Response},
};
use base64::{Engine, engine::general_purpose::URL_SAFE};
use fernet::Fernet;
use jiff::{Timestamp, tz::TimeZone};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use sqlx::SqliteConnection;

use crate::{
    admission::{self, ClaimWriter, audit},
    auth::{Admin, AuthError, standards::scope},
    queue::{Queue, QueueError},
    recovery::SecretStore,
    stop,
};

use super::{ChangeClass, Request, plan::Plan};

type Window = (Value, BTreeMap<String, String>);

#[derive(Clone)]
pub(crate) struct Service {
    pub(super) store: SecretStore,
    proof_key: Fernet,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Submission {
    draft: Request,
    proof: Option<String>,
}

#[derive(Clone, Deserialize, Eq, PartialEq, Serialize)]
struct Revision {
    draft: [u8; 32],
    plan: [u8; 32],
    cutoff: i64,
}

const APPROVAL_VERSION: u32 = 1;

#[derive(Deserialize, Serialize)]
struct ApprovalEnvelope {
    v: u32,
    draft: Request,
    approved_revision: Revision,
    #[serde(default)]
    window_key: String,
}

impl ApprovalEnvelope {
    fn decode(intent: &str) -> Result<Self, QueueError> {
        let approved: Self =
            serde_json::from_str(intent).map_err(|_| QueueError::TransitionRejected)?;
        if approved.v != APPROVAL_VERSION {
            return Err(QueueError::TransitionRejected);
        }
        Ok(approved)
    }
}

#[derive(Debug, thiserror::Error)]
pub(super) enum Error {
    #[error(transparent)]
    Auth(#[from] AuthError),
    #[error("Configuration writes are stopped.")]
    Stopped,
    #[error("The draft has no eligible targets.")]
    NoTargets,
    #[error("The change class is Unknown.")]
    Unknown,
    #[error("Approval requires targets in one site.")]
    MultipleSites,
    #[error("Preview the current draft again.")]
    Stale,
    #[error("This key already identifies a different job.")]
    Conflict,
    #[error("The configuration queue is unavailable.")]
    Queue(#[from] QueueError),
    #[error(transparent)]
    Preview(#[from] super::Error),
}

impl From<sqlx::Error> for Error {
    fn from(error: sqlx::Error) -> Self {
        Self::Auth(error.into())
    }
}

impl From<serde_json::Error> for Error {
    fn from(error: serde_json::Error) -> Self {
        Self::Preview(error.into())
    }
}

impl IntoResponse for Error {
    fn into_response(self) -> Response {
        let status = match self {
            Self::Auth(error) => return error.into_response(),
            Self::NoTargets | Self::Unknown | Self::MultipleSites => {
                StatusCode::UNPROCESSABLE_ENTITY
            }
            Self::Stopped | Self::Stale | Self::Conflict => StatusCode::CONFLICT,
            Self::Preview(error) => return error.into_response(),
            Self::Queue(_) => StatusCode::SERVICE_UNAVAILABLE,
        };
        let mut body = json!({"detail": self.to_string()});
        if matches!(self, Self::Unknown) {
            body["change_class"] = json!(ChangeClass::Unknown);
        }
        (status, Json(body)).into_response()
    }
}

fn revision(draft: &Request, plan: &Plan, window: &Window, epoch: i64) -> Result<Revision, Error> {
    if plan.targets.is_empty() {
        return Err(Error::NoTargets);
    }
    let class = plan.class();
    if class == ChangeClass::Unknown || !plan.gaps.is_empty() {
        return Err(Error::Unknown);
    }
    let cutoff = window.0["cutoff_utc_ms"].as_i64().ok_or(Error::Stale)?;
    let scope_index = scope::precedence(&draft.scope.level);
    let mut hash = Sha256::new();
    for target in &plan.targets {
        if target.scopes[scope_index].as_ref() != Some(&draft.scope.id) {
            return Err(Error::Stale);
        }
        hash.update(serde_json::to_vec(&(
            target,
            &target.scopes,
            &target.revisions,
            target.patch_digest,
        ))?);
    }
    hash.update(serde_json::to_vec(&(
        class,
        &plan.impact,
        &plan.impact.topology,
        &window.0["start_date"],
        cutoff,
        epoch,
        &window.1,
    ))?);
    hash.update(include_bytes!("../standards/capability/mod.rs"));
    Ok(Revision {
        draft: digest(&serde_json::to_value(draft)?),
        plan: hash.finalize().into(),
        cutoff,
    })
}

pub(crate) fn digest(value: &Value) -> [u8; 32] {
    let mut normalized = value.clone();
    normalized.sort_all_objects();
    Sha256::digest(normalized.to_string()).into()
}

fn revalidate(
    approved: Option<&Revision>,
    draft: &Request,
    plan: &Plan,
    window: &Window,
    epoch: i64,
    now: Timestamp,
) -> Result<(), Error> {
    let current = revision(draft, plan, window, epoch)?;
    if approved != Some(&current) || now.as_millisecond() >= current.cutoff {
        return Err(Error::Stale);
    }
    Ok(())
}

impl Service {
    pub(crate) fn new(store: SecretStore) -> Result<Self, AuthError> {
        let mut bytes = zeroize::Zeroizing::new([0; 32]);
        getrandom::fill(bytes.as_mut()).map_err(|_| AuthError::Crypto)?;
        let key = zeroize::Zeroizing::new(URL_SAFE.encode(bytes.as_ref()));
        let proof_key = Fernet::new(&key).ok_or(AuthError::Crypto)?;
        Ok(Self { store, proof_key })
    }

    pub(super) fn proof(
        &self,
        actor: &str,
        draft: &Request,
        plan: &Plan,
        window: &Window,
        epoch: i64,
    ) -> Result<Option<String>, super::Error> {
        match revision(draft, plan, window, epoch) {
            Ok(revision) => Ok(Some(
                self.proof_key
                    .encrypt(&serde_json::to_vec(&(actor, revision))?),
            )),
            Err(Error::Preview(error)) => Err(error),
            Err(_) => Ok(None),
        }
    }
}

pub(super) async fn restore_epoch(conn: &mut SqliteConnection) -> sqlx::Result<i64> {
    sqlx::query_scalar("SELECT COALESCE(max(id), 0) FROM recovery_restores")
        .fetch_one(conn)
        .await
}

async fn active_admin_id(conn: &mut SqliteConnection, username: &str) -> Result<i64, Error> {
    Ok(sqlx::query_scalar(
        "SELECT id FROM users WHERE username = ? AND role = 'admin' AND enabled = 1",
    )
    .bind(username)
    .fetch_optional(conn)
    .await?
    .ok_or(AuthError::Forbidden)?)
}

pub(super) async fn approve(
    State(state): State<Service>,
    Extension(service): Extension<admission::Service>,
    Extension(admin): Extension<Admin>,
    headers: HeaderMap,
    body: Result<Json<Submission>, JsonRejection>,
) -> Result<(StatusCode, Json<Value>), Error> {
    let Json(Submission { draft, proof }) = body.map_err(|_| AuthError::Input)?;
    let key = admission::key(&headers)?.ok_or(AuthError::Input)?;
    let fields = draft.fields().map_err(|_| AuthError::Input)?;
    let intent_digest = digest(&serde_json::to_value(&draft)?);
    let username = admin.username();
    let request_id = admin.request_id();
    let _slot = state.store.slot_readers.read().await;
    let mut tx = service.pool().begin_with("BEGIN IMMEDIATE").await?;
    if stop::stopped(&mut tx).await? {
        for outcome in [audit::Outcome::Refused, audit::Outcome::NoWrite] {
            audit::record(&mut tx, username, request_id, "write", None, outcome).await?;
        }
        tx.commit().await?;
        return Err(Error::Stopped);
    }
    let actor_id = active_admin_id(&mut tx, username).await?;
    if let Some((id, prior)) = admission::lookup(&mut tx, actor_id, &key).await? {
        if prior != intent_digest {
            return Err(Error::Conflict);
        }
        let window_key = stored_window_key_of(&mut tx, id).await?;
        return Ok(accepted(id, &intent_digest, &window_key));
    }

    let now = Timestamp::now();
    let plan = super::plan::read(
        &state.store,
        &mut tx,
        &draft.scope,
        &draft.apply_method,
        fields,
        now,
    )
    .await?;
    let window = super::window::read(&mut tx, now).await?;
    let approved: Option<Revision> = proof
        .and_then(|proof| state.proof_key.decrypt(&proof).ok())
        .and_then(|payload| serde_json::from_slice(&payload).ok())
        .filter(|(actor, _): &(String, Revision)| actor == username)
        .map(|(_, revision)| revision);
    revalidate(
        approved.as_ref(),
        &draft,
        &plan,
        &window,
        restore_epoch(&mut tx).await?,
        Timestamp::now(),
    )?;
    let approved = approved.ok_or(Error::Stale)?;
    let site_index = scope::precedence("site");
    let site = plan
        .targets
        .first()
        .and_then(|target| target.scopes[site_index].as_ref())
        .filter(|site| {
            plan.targets
                .iter()
                .all(|target| target.scopes[site_index].as_ref() == Some(*site))
        })
        .ok_or(Error::MultipleSites)?;
    let targets: Vec<_> = plan.targets.iter().map(|target| target.device_id).collect();
    let id = Queue::<ClaimWriter>::insert_admitted(&mut tx, request_id, site, now.as_millisecond())
        .await?;
    let window_key = window_key_of(&window);
    let intent = ApprovalEnvelope {
        v: APPROVAL_VERSION,
        draft,
        approved_revision: approved,
        window_key: window_key.clone(),
    };
    sqlx::query(
        "INSERT INTO config_job_admission
         (job_id, actor_id, actor, request_id, key_digest, intent_digest, intent_json, target_ids, claim_window_ordinal)
         VALUES (?, ?, ?, ?, ?, ?, ?, ?, 1)",
    )
    .bind(id)
    .bind(actor_id)
    .bind(username)
    .bind(request_id)
    .bind(key)
    .bind(intent_digest.as_slice())
    .bind(serde_json::to_string(&intent)?)
    .bind(serde_json::to_string(&targets)?)
    .execute(&mut *tx)
    .await?;
    create_ap_stage(&mut tx, id, &targets, now.as_millisecond()).await?;
    audit::record(
        &mut tx,
        username,
        request_id,
        "write",
        Some(id),
        audit::Outcome::Accepted,
    )
    .await?;
    tx.commit().await?;
    service.job_revision.send_replace(());
    Ok(accepted(id, &intent_digest, &window_key))
}

fn hex_digest(bytes: &[u8; 32]) -> String {
    let mut hex = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        use std::fmt::Write as _;
        let _ = write!(&mut hex, "{byte:02x}");
    }
    hex
}

fn utc_date_of(cutoff_ms: i64) -> String {
    Timestamp::from_millisecond(cutoff_ms).map_or_else(
        |_| String::new(),
        |timestamp| TimeZone::UTC.to_datetime(timestamp).date().to_string(),
    )
}

fn window_key_of(window: &Window) -> String {
    if let Some(start_date) = window.0["start_date"]
        .as_str()
        .filter(|value| !value.is_empty())
    {
        return start_date.to_owned();
    }
    if let Some(cutoff) = window.0["cutoff_utc_ms"].as_i64() {
        let key = utc_date_of(cutoff);
        if !key.is_empty() {
            return key;
        }
    }
    utc_date_of(Timestamp::now().as_millisecond())
}

fn stored_window_key(envelope: &ApprovalEnvelope) -> String {
    if !envelope.window_key.is_empty() {
        return envelope.window_key.clone();
    }
    let key = utc_date_of(envelope.approved_revision.cutoff);
    if !key.is_empty() {
        return key;
    }
    utc_date_of(Timestamp::now().as_millisecond())
}

pub(crate) fn approved_window_key(intent: &str) -> Option<String> {
    ApprovalEnvelope::decode(intent)
        .ok()
        .map(|envelope| stored_window_key(&envelope))
}

async fn stored_window_key_of(
    tx: &mut sqlx::Transaction<'_, sqlx::Sqlite>,
    job_id: i64,
) -> Result<String, Error> {
    let intent: Option<String> =
        sqlx::query_scalar("SELECT intent_json FROM config_job_admission WHERE job_id = ?")
            .bind(job_id)
            .fetch_optional(&mut **tx)
            .await?;
    Ok(intent
        .as_deref()
        .and_then(approved_window_key)
        .unwrap_or_else(|| utc_date_of(Timestamp::now().as_millisecond())))
}

fn accepted(id: i64, intent_digest: &[u8; 32], window_key: &str) -> (StatusCode, Json<Value>) {
    (
        StatusCode::ACCEPTED,
        Json(json!({
            "job_id": id,
            "plan_digest": hex_digest(intent_digest),
            "window_key": window_key,
        })),
    )
}

async fn create_ap_stage(
    tx: &mut sqlx::Transaction<'_, sqlx::Sqlite>,
    job_id: i64,
    targets: &[i64],
    now_ms: i64,
) -> Result<(), Error> {
    let targets_json = serde_json::to_string(targets)?;
    sqlx::query(
        "INSERT INTO config_job_stages (job_id, state, stage_targets_json, updated_at)
         VALUES (?, 'ap_pending', ?, ?)",
    )
    .bind(job_id)
    .bind(targets_json)
    .bind(now_ms)
    .execute(&mut **tx)
    .await?;
    sqlx::query(
        "INSERT INTO config_stage_events (job_id, from_state, to_state, detail, at)
         VALUES (?, 'new', 'ap_pending', 'approved config stage admitted', ?)",
    )
    .bind(job_id)
    .bind(now_ms)
    .execute(&mut **tx)
    .await?;
    Ok(())
}

/// Resolve the requested fields using the same scope precedence as preview.
pub(crate) async fn effective_patch(
    conn: &mut SqliteConnection,
    intent: &str,
    target_id: i64,
) -> Result<Value, QueueError> {
    let approved = ApprovalEnvelope::decode(intent)?;
    let draft = &approved.draft;
    let fields = draft.fields().map_err(|_| QueueError::TransitionRejected)?;
    let assignments = scope::device_assignments(conn, target_id)
        .await
        .map_err(|_| QueueError::TransitionRejected)?;
    let (effective, _) = super::plan::overlay(&assignments, &draft.scope, fields)
        .map_err(|_| QueueError::TransitionRejected)?;
    Ok(super::plan::requested_patch(fields, &effective))
}

/// Recompute the current scope and class in the permit transaction.
/// Return the exclusive firmware freshness deadline in UTC milliseconds.
/// Hold when approval is missing, stale, or ineligible.
/// Acquire the secret-slot read guard before opening the transaction.
pub(crate) async fn check_permit(
    store: &SecretStore,
    conn: &mut SqliteConnection,
    job_id: i64,
    target_id: i64,
    now: Timestamp,
    capture: Option<(&str, [u8; 32])>,
) -> Result<i64, QueueError> {
    let (intent, armed_digest): (String, Vec<u8>) = sqlx::query_as(
        "SELECT intent_json, intent_digest FROM config_job_admission WHERE job_id = ?",
    )
    .bind(job_id)
    .fetch_one(&mut *conn)
    .await?;
    let approved = ApprovalEnvelope::decode(&intent)?;
    if capture.is_some() && armed_digest != approved.approved_revision.draft {
        return Err(QueueError::TransitionRejected);
    }
    let draft = &approved.draft;
    let fields = draft.fields().map_err(|_| QueueError::TransitionRejected)?;
    let plan = super::plan::read(store, conn, &draft.scope, &draft.apply_method, fields, now)
        .await
        .map_err(|error| match error {
            super::Error::Database(error) => QueueError::Storage(error),
            _ => QueueError::TransitionRejected,
        })?;
    let window = super::window::read(conn, now).await?;
    approved.check_permit(
        &plan,
        &window,
        restore_epoch(conn).await?,
        now,
        target_id,
        capture,
    )
}

impl ApprovalEnvelope {
    fn check_permit(
        &self,
        plan: &Plan,
        window: &Window,
        epoch: i64,
        now: Timestamp,
        target_id: i64,
        capture: Option<(&str, [u8; 32])>,
    ) -> Result<i64, QueueError> {
        let target = plan
            .targets
            .iter()
            .find(|target| target.device_id == target_id)
            .ok_or(QueueError::TransitionRejected)?;
        let requires_capture =
            self.draft.apply_method == crate::auth::standards::capability::TACHYON_NTP_METHOD;
        if requires_capture != capture.is_some()
            || capture.is_some_and(|(firmware, patch_digest)| {
                target.firmware.as_deref() != Some(firmware) || target.patch_digest != patch_digest
            })
        {
            return Err(QueueError::TransitionRejected);
        }
        revalidate(
            Some(&self.approved_revision),
            &self.draft,
            plan,
            window,
            epoch,
            now,
        )
        .map_err(|_| QueueError::TransitionRejected)?;
        plan.firmware_fresh_until_ms
            .ok_or(QueueError::TransitionRejected)
    }
}

#[cfg(test)]
#[path = "approval_tests.rs"]
mod tests;

#[cfg(test)]
pub(crate) use tests::approve_fixture_job;
