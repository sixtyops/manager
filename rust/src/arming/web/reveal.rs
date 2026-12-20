//! One hardware assertion authorizes one device and its exact recovery versions.

use axum::{
    Extension, Json, Router,
    body::Bytes,
    extract::{Path, State},
    http::{HeaderMap, header},
    response::{IntoResponse, Response},
    routing::post,
};
use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use sqlx::SqliteConnection;
use url::Url;
use zeroize::Zeroizing;

use super::{
    Verify,
    key_proof::{Scope, authorize_scoped},
    random_challenge,
};
use crate::{
    auth::{Admin, AuthError, active_https_admin},
    recovery::SecretStore,
};

type Service = (SecretStore, Url);

pub(crate) fn reveal_router(store: SecretStore, origin: &Url) -> Router {
    Router::new()
        .route(
            "/api/devices/{id}/credential/reveal/challenge",
            post(challenge),
        )
        .route("/api/devices/{id}/credential/reveal", post(reveal))
        .with_state((store, origin.clone()))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Request {
    #[serde(default)]
    reason: String,
    assertion: Option<Verify>,
}

#[derive(Serialize, sqlx::FromRow)]
struct Target {
    device_id: i64,
    ip: String,
    secret_id: String,
    active_version: i64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pending_new_version: Option<i64>,
}

struct Intent {
    uid: i64,
    target: Target,
    detail: Value,
    digest: [u8; 32],
}

async fn intent(
    conn: &mut SqliteConnection,
    origin: &Url,
    admin: &Admin,
    headers: &HeaderMap,
    id: i64,
    reason: &str,
) -> Result<Intent, AuthError> {
    let reason = reason.trim();
    if reason.is_empty() || reason.len() > 512 || reason.chars().any(char::is_control) {
        return Err(AuthError::Input);
    }
    if origin.scheme() != "https" {
        return Err(AuthError::Forbidden);
    }
    let uid = active_https_admin(conn, headers, admin).await?;
    let target = sqlx::query_as::<_, Target>(
        "SELECT d.id AS device_id,d.ip,d.secret_id,d.secret_version AS active_version,
                r.new_secret_version AS pending_new_version
         FROM devices d JOIN secret_versions s ON s.secret_id=d.secret_id
           AND s.version=d.secret_version AND s.state='verified'
         LEFT JOIN password_rotations r ON r.device_id=d.id
           AND r.state IN ('staged','dispatched','recovery_pending')
         WHERE d.id=? AND (r.id IS NULL OR
           (r.secret_id=d.secret_id AND r.old_secret_version=d.secret_version))",
    )
    .bind(id)
    .fetch_optional(&mut *conn)
    .await?
    .ok_or(AuthError::Forbidden)?;
    // Chain per device. A concurrent reveal for this device invalidates the earlier challenge.
    let previous: Option<String> = sqlx::query_scalar(
        "SELECT detail_json FROM audit_events WHERE action='secret.revealed' AND target=? ORDER BY id DESC LIMIT 1",
    ).bind(id.to_string()).fetch_optional(conn).await?;
    let detail = json!({
        "action":"secret.revealed", "actor":admin.username(), "device_id":id,
        "ip":target.ip, "secret_id":target.secret_id, "active_version":target.active_version,
        "pending_new_version":target.pending_new_version, "reason":reason,
        "previous_sha256":previous.map(|row| URL_SAFE_NO_PAD.encode(Sha256::digest(row))),
    });
    let digest = Sha256::digest(detail.to_string()).into();
    Ok(Intent {
        uid,
        target,
        detail,
        digest,
    })
}

async fn challenge(
    State((store, origin)): State<Service>,
    Extension(admin): Extension<Admin>,
    Path(id): Path<i64>,
    headers: HeaderMap,
    Json(input): Json<Request>,
) -> Result<Json<Value>, AuthError> {
    let mut tx = store.database.begin_with("BEGIN IMMEDIATE").await?;
    let intent = intent(&mut tx, &origin, &admin, &headers, id, &input.reason).await?;
    let credentials: Vec<Vec<u8>> = sqlx::query_scalar(
        "SELECT credential_id FROM hardware_keys WHERE user_id=? AND revoked_at IS NULL
         AND hardware_attested=1 AND dev_bench_key=0 ORDER BY id",
    )
    .bind(intent.uid)
    .fetch_all(&mut *tx)
    .await?;
    if credentials.is_empty() {
        return Err(AuthError::ArmingKeyProofRequired);
    }
    let mut challenge = random_challenge()?;
    challenge.extend(intent.digest);
    sqlx::query("DELETE FROM arming_challenges WHERE expires_at<=unixepoch()")
        .execute(&mut *tx)
        .await?;
    let challenge_id: i64 = sqlx::query_scalar(
        "INSERT INTO arming_challenges(challenge,user_id,purpose,window_key,expires_at)
         VALUES (?,?,'register','secret.revealed',unixepoch()+60) RETURNING id",
    )
    .bind(&challenge)
    .bind(intent.uid)
    .fetch_one(&mut *tx)
    .await?;
    tx.commit().await?;
    Ok(Json(json!({
        "id":challenge_id, "challenge":URL_SAFE_NO_PAD.encode(challenge), "expires_in":60,
        "allow_credentials":credentials.into_iter().map(|c| URL_SAFE_NO_PAD.encode(c)).collect::<Vec<_>>(),
        "require_hardware_key":true, "target":intent.target
    })))
}

#[derive(Deserialize)]
struct Login {
    username: Zeroizing<String>,
    password: Zeroizing<String>,
}

#[derive(Serialize)]
struct Disclosure<'a> {
    #[serde(flatten)]
    target: &'a Target,
    username: &'a str,
    password: &'a str,
    #[serde(skip_serializing_if = "Option::is_none")]
    pending_new_password: Option<&'a str>,
}

async fn credentials(
    store: &SecretStore,
    conn: &mut SqliteConnection,
    target: &Target,
    reason: &str,
) -> Result<Bytes, AuthError> {
    let (generation, keys) = store
        .verified_keyring(conn)
        .await
        .map_err(|_| AuthError::Crypto)?;
    let read = async |conn: &mut SqliteConnection, version: i64, pending: bool| {
        let bytes = SecretStore::read_secret_in(
            conn,
            &target.secret_id,
            pending.then_some(version),
            Some(version),
            false,
            (generation, &keys),
        )
        .await
        .map_err(|_| AuthError::Crypto)?;
        let login: Login = serde_json::from_slice(&bytes).map_err(|_| AuthError::Crypto)?;
        if login.password.is_empty() || reason.contains(login.password.as_str()) {
            return Err(AuthError::Input);
        }
        Ok(login)
    };
    let active = read(conn, target.active_version, false).await?;
    let pending = match target.pending_new_version {
        Some(version) => {
            let new = read(conn, version, true).await?;
            if new.username != active.username {
                return Err(AuthError::Crypto);
            }
            Some(new)
        }
        None => None,
    };
    let response = Disclosure {
        target,
        username: &active.username,
        password: &active.password,
        pending_new_password: pending.as_ref().map(|v| v.password.as_str()),
    };
    let mut body = Zeroizing::new(Vec::new());
    serde_json::to_writer(&mut *body, &response).map_err(|_| AuthError::Crypto)?;
    Ok(Bytes::from_owner(body))
}

async fn reveal(
    State((store, origin)): State<Service>,
    Extension(admin): Extension<Admin>,
    Path(id): Path<i64>,
    headers: HeaderMap,
    Json(input): Json<Request>,
) -> Result<Response, AuthError> {
    let _slot = store.slot_readers.read().await;
    let mut tx = store.database.begin_with("BEGIN IMMEDIATE").await?;
    let Intent {
        uid,
        target,
        mut detail,
        digest,
    } = intent(&mut tx, &origin, &admin, &headers, id, &input.reason).await?;
    let assertion = input.assertion.ok_or(AuthError::ArmingKeyProofRequired)?;
    let key_id = authorize_scoped(&mut tx, &origin, uid, Scope::Reveal(digest), &assertion).await?;
    let body = credentials(&store, &mut tx, &target, &input.reason).await?;
    // Retain the signed challenge after expired challenges are removed.
    detail["key_id"] = json!(key_id);
    detail["assertion"] = json!(assertion);
    sqlx::query(
        "INSERT INTO audit_events(actor,request_id,action,target,detail_json)
         VALUES(?,?,'secret.revealed',?,?) RETURNING id",
    )
    .bind(admin.username())
    .bind(admin.request_id())
    .bind(id.to_string())
    .bind(detail.to_string())
    .fetch_one(&mut *tx)
    .await?;
    tx.commit().await?;
    Ok((
        [
            (header::CACHE_CONTROL, "no-store"),
            (header::PRAGMA, "no-cache"),
            (header::CONTENT_TYPE, "application/json"),
        ],
        body,
    )
        .into_response())
}
