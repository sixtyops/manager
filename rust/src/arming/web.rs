mod key_proof;

use key_proof::{KeyOperation, active_key_count, authorize_key_change, key_challenge};

use axum::{
    Json, Router,
    extract::{Path, State},
    http::StatusCode,
    response::{IntoResponse, Response},
    routing::{delete, get, post},
};
use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
use p256::ecdsa::VerifyingKey;
use serde::{Deserialize, Serialize};
use serde_json::json;
use sha2::Digest;
use sqlx::{FromRow, Row, SqlitePool};
use url::Url;

use crate::{
    arming::{valid_digest, verify_assertion},
    auth::{Admin, AuthError, InventoryActor},
};

#[derive(Clone)]
pub(super) struct Web {
    pub(super) pool: SqlitePool,
    pub(super) origin: Url,
    roots: Vec<x509_cert::Certificate>,
}

#[derive(Deserialize)]
struct Stage {
    plan_digest: String,
    window_key: String,
}
#[derive(Deserialize)]
struct Register {
    challenge_id: i64,
    credential_id: String,
    public_key_sec1: String,
    client_data_json: String,
    authenticator_data: String,
    attestation_x5c: Vec<String>,
    attestation_signature: String,
    attestation_format: Option<String>,
    label: String,
    assertion: Option<Verify>,
}
#[derive(Deserialize)]
struct Verify {
    challenge_id: i64,
    credential_id: String,
    client_data_json: String,
    authenticator_data: String,
    signature: String,
}
#[derive(Debug, thiserror::Error)]
enum WebError {
    #[error(transparent)]
    Auth(#[from] AuthError),
    #[error("Touch an existing YubiKey to authorize this key change.")]
    KeyProofRequired,
    #[error("You cannot revoke the last active YubiKey. Use out-of-band recovery.")]
    LastKey,
    #[error(transparent)]
    ScheduledWindow(#[from] super::ScheduledWindowError),
}

impl From<sqlx::Error> for WebError {
    fn from(error: sqlx::Error) -> Self {
        Self::Auth(error.into())
    }
}

impl IntoResponse for WebError {
    fn into_response(self) -> Response {
        let status = match self {
            Self::Auth(error) => return error.into_response(),
            Self::KeyProofRequired => StatusCode::FORBIDDEN,
            Self::LastKey => StatusCode::CONFLICT,
            Self::ScheduledWindow(_) => StatusCode::BAD_REQUEST,
        };
        (status, Json(json!({"detail": self.to_string()}))).into_response()
    }
}

#[derive(Deserialize)]
struct Consume {
    plan_digest: String,
    window_key: String,
}
#[derive(Serialize, FromRow)]
struct Key {
    id: i64,
    label: String,
    registered_at: i64,
    revoked_at: Option<i64>,
}

pub(crate) fn admin_router(
    pool: SqlitePool,
    origin: &Url,
    roots: Vec<x509_cert::Certificate>,
) -> Router {
    let web = Web {
        pool,
        origin: origin.clone(),
        roots,
    };
    Router::new()
        .route("/api/arming/keys/challenge", post(register_challenge))
        .route("/api/arming/keys/assertion-challenge", post(key_challenge))
        .route("/api/arming/keys", post(register).get(list_keys))
        .route("/api/arming/keys/{id}", delete(revoke))
        .route("/api/arming/verify", post(verify))
        .route("/api/audit/verify", get(super::verify_audit::verify_audit))
        .route("/api/arming/grants/{id}", get(grant_status))
        .route("/api/arming/grants/consume", post(consume))
        .with_state(web)
}

pub(crate) fn operator_router(pool: SqlitePool) -> Router {
    Router::new()
        .route("/api/arming/challenges", post(stage))
        .with_state(pool)
}

async fn user_id(pool: &SqlitePool, username: &str) -> Result<i64, AuthError> {
    sqlx::query_scalar(
        "SELECT id FROM users WHERE username=? COLLATE NOCASE AND enabled=1 AND role='admin'",
    )
    .bind(username)
    .fetch_one(pool)
    .await
    .map_err(AuthError::from)
}

async fn register_challenge(
    State(web): State<Web>,
    admin: axum::Extension<Admin>,
) -> Result<Json<serde_json::Value>, AuthError> {
    let challenge = random_challenge()?;
    let id = user_id(&web.pool, admin.username()).await?;
    sqlx::query("DELETE FROM arming_challenges WHERE expires_at <= unixepoch()")
        .execute(&web.pool)
        .await?;
    let inserted = sqlx::query("INSERT INTO arming_challenges (challenge,user_id,purpose,expires_at) VALUES (?,?,'register',unixepoch()+60) RETURNING id")
        .bind(&challenge).bind(id).fetch_one(&web.pool).await?;
    Ok(Json(
        json!({"id": inserted.get::<i64,_>("id"), "challenge": URL_SAFE_NO_PAD.encode(challenge), "expires_in":60}),
    ))
}

fn random_challenge() -> Result<Vec<u8>, AuthError> {
    let mut bytes = vec![0_u8; 32];
    getrandom::fill(&mut bytes).map_err(|_| AuthError::Crypto)?;
    Ok(bytes)
}

async fn register(
    State(web): State<Web>,
    admin: axum::Extension<Admin>,
    Json(input): Json<Register>,
) -> Result<Json<Key>, WebError> {
    let credential = URL_SAFE_NO_PAD
        .decode(input.credential_id)
        .map_err(|_| AuthError::Input)?;
    let public_key = URL_SAFE_NO_PAD
        .decode(input.public_key_sec1)
        .map_err(|_| AuthError::Input)?;
    if public_key.len() != 65 || public_key.first() != Some(&4) {
        return Err(AuthError::Input.into());
    }
    VerifyingKey::from_sec1_bytes(&public_key).map_err(|_| AuthError::Input)?;
    let client_json = URL_SAFE_NO_PAD
        .decode(input.client_data_json)
        .map_err(|_| AuthError::Input)?;
    let auth_data = URL_SAFE_NO_PAD
        .decode(input.authenticator_data)
        .map_err(|_| AuthError::Input)?;
    if input.label.trim().is_empty() || input.label.len() > 120 {
        return Err(AuthError::Input.into());
    }
    if credential.is_empty() || credential.len() > 1024 {
        return Err(AuthError::Input.into());
    }
    if input.attestation_format.as_deref() != Some("packed") {
        tracing::warn!(
            format = input.attestation_format.as_deref().unwrap_or("missing"),
            "arming.key_register_rejected_format"
        );
        return Err(AuthError::Input.into());
    }
    let id = user_id(&web.pool, admin.username()).await?;
    let mut tx = web.pool.begin_with("BEGIN IMMEDIATE").await?;
    if active_key_count(&mut tx).await? > 0 {
        authorize_key_change(
            &mut tx,
            &web.origin,
            id,
            KeyOperation::Enroll,
            input.assertion,
        )
        .await?;
    }
    let row=sqlx::query("SELECT challenge,expires_at,used_at,unixepoch() AS now FROM arming_challenges WHERE id=? AND user_id=? AND purpose='register' AND window_key IS NULL")
        .bind(input.challenge_id).bind(id).fetch_optional(&mut *tx).await?.ok_or(AuthError::Input)?;
    let challenge: Vec<u8> = row.try_get("challenge")?;
    super::ensure_challenge_live(
        row.try_get("expires_at")?,
        row.try_get("used_at")?,
        row.try_get("now")?,
    )
    .map_err(|_| AuthError::Input)?;
    let fingerprint = verify_registration(
        &web.origin,
        &challenge,
        &client_json,
        &auth_data,
        &credential,
        &public_key,
        &input.attestation_x5c,
        &input.attestation_signature,
        &web.roots,
    )
    .map_err(|()| {
        tracing::warn!(
            roots = web.roots.len(),
            x5c_len = input.attestation_x5c.len(),
            flags = auth_data.get(32).copied().unwrap_or_default(),
            "arming.key_register_rejected_attestation"
        );
        if web.roots.is_empty() {
            AuthError::AttestationRootsUnconfigured
        } else {
            AuthError::Input
        }
    })?;
    let used=sqlx::query("UPDATE arming_challenges SET used_at=unixepoch() WHERE id=? AND used_at IS NULL AND expires_at>unixepoch()")
        .bind(input.challenge_id).execute(&mut *tx).await?;
    if used.rows_affected() != 1 {
        return Err(AuthError::Input.into());
    }
    let key = sqlx::query("INSERT INTO hardware_keys (user_id,credential_id,public_key_sec1,label) VALUES (?,?,?,?) RETURNING id,registered_at,revoked_at")
        .bind(id).bind(credential).bind(public_key).bind(&input.label).fetch_one(&mut *tx).await?;
    audit(
        &mut tx,
        admin.username(),
        admin.request_id(),
        "arming.key_registered",
        key.get("id"),
        json!({"result":"accepted", "aaguid":auth_data.get(37..53).map(|v| URL_SAFE_NO_PAD.encode(v)), "attestation_format":input.attestation_format, "attestation_certificate_sha256":fingerprint}),
    )
    .await?;
    tx.commit().await?;
    Ok(Json(Key {
        id: key.get("id"),
        label: input.label,
        registered_at: key.get("registered_at"),
        revoked_at: None,
    }))
}

async fn list_keys(State(web): State<Web>) -> Result<Json<Vec<Key>>, AuthError> {
    let rows = sqlx::query_as::<_, Key>(
        "SELECT id,label,registered_at,revoked_at FROM hardware_keys ORDER BY id",
    )
    .fetch_all(&web.pool)
    .await?;
    Ok(Json(rows))
}

async fn revoke(
    State(web): State<Web>,
    admin: axum::Extension<Admin>,
    Path(id): Path<i64>,
    assertion: Option<Json<Verify>>,
) -> Result<Json<serde_json::Value>, WebError> {
    let uid = user_id(&web.pool, admin.username()).await?;
    let mut tx = web.pool.begin_with("BEGIN IMMEDIATE").await?;
    if active_key_count(&mut tx).await? <= 1 {
        return Err(WebError::LastKey);
    }
    authorize_key_change(
        &mut tx,
        &web.origin,
        uid,
        KeyOperation::Revoke { key_id: id },
        assertion.map(|Json(proof)| proof),
    )
    .await?;
    let updated = sqlx::query(
        "UPDATE hardware_keys SET revoked_at=unixepoch() WHERE id=? AND revoked_at IS NULL",
    )
    .bind(id)
    .execute(&mut *tx)
    .await?;
    if updated.rows_affected() == 0 {
        return Err(AuthError::Input.into());
    }
    sqlx::query(
        "UPDATE armed_grants SET revoked_at=unixepoch() WHERE key_id=? AND revoked_at IS NULL",
    )
    .bind(id)
    .execute(&mut *tx)
    .await?;
    audit(
        &mut tx,
        admin.username(),
        admin.request_id(),
        "arming.key_revoked",
        id,
        json!({"result":"accepted"}),
    )
    .await?;
    tx.commit().await?;
    Ok(Json(json!({"id":id,"revoked":true})))
}

async fn stage(
    State(pool): State<SqlitePool>,
    axum::Extension(actor): axum::Extension<InventoryActor>,
    Json(input): Json<Stage>,
) -> Result<Json<serde_json::Value>, AuthError> {
    if !valid_digest(&input.plan_digest)
        || input.window_key.is_empty()
        || input.window_key.len() > 200
    {
        return Err(AuthError::Input);
    }
    if !actor.is_admin() {
        return Err(AuthError::Forbidden);
    }
    let (uid, _) = actor.identity();
    let challenge = random_challenge()?;
    sqlx::query("DELETE FROM arming_challenges WHERE expires_at <= unixepoch()")
        .execute(&pool)
        .await?;
    let id:i64=sqlx::query_scalar("INSERT INTO arming_challenges (challenge,user_id,purpose,plan_digest,window_key,expires_at) VALUES (?,?,'arm',?,?,unixepoch()+120) RETURNING id")
        .bind(&challenge).bind(uid).bind(input.plan_digest).bind(input.window_key).fetch_one(&pool).await?;
    let credentials: Vec<Vec<u8>> = sqlx::query_scalar(
        "SELECT k.credential_id FROM hardware_keys k JOIN users u ON u.id=k.user_id AND u.enabled=1 AND u.role='admin' WHERE k.user_id=? AND k.revoked_at IS NULL ORDER BY k.id",
    )
    .bind(uid)
    .fetch_all(&pool)
    .await?;
    let allow_credentials: Vec<String> = credentials
        .into_iter()
        .map(|cred| URL_SAFE_NO_PAD.encode(cred))
        .collect();
    Ok(Json(
        json!({"id":id,"challenge":URL_SAFE_NO_PAD.encode(challenge),"expires_in":120,"allow_credentials":allow_credentials}),
    ))
}

async fn consume(
    State(web): State<Web>,
    axum::Extension(admin): axum::Extension<Admin>,
    Json(input): Json<Consume>,
) -> Result<Json<serde_json::Value>, AuthError> {
    let mut tx = web.pool.begin_with("BEGIN IMMEDIATE").await?;
    let id = super::consume_fresh_grant(&mut tx, &input.plan_digest, &input.window_key)
        .await
        .map_err(|_| AuthError::Input)?;
    audit(
        &mut tx,
        admin.username(),
        admin.request_id(),
        "arming.grant_consumed",
        id,
        json!({"result":"accepted"}),
    )
    .await?;
    tx.commit().await?;
    Ok(Json(json!({"id":id,"consumed":true})))
}

#[allow(clippy::too_many_lines)]
async fn verify(
    State(web): State<Web>,
    admin: axum::Extension<Admin>,
    Json(input): Json<Verify>,
) -> Result<Json<serde_json::Value>, WebError> {
    let credential = URL_SAFE_NO_PAD
        .decode(input.credential_id)
        .map_err(|_| AuthError::Input)?;
    let client = URL_SAFE_NO_PAD
        .decode(input.client_data_json)
        .map_err(|_| AuthError::Input)?;
    let auth_data = URL_SAFE_NO_PAD
        .decode(input.authenticator_data)
        .map_err(|_| AuthError::Input)?;
    let signature = URL_SAFE_NO_PAD
        .decode(input.signature)
        .map_err(|_| AuthError::Input)?;
    let uid = user_id(&web.pool, admin.username()).await?;
    let mut tx = web.pool.begin_with("BEGIN IMMEDIATE").await?;
    if crate::stop::stopped(&mut tx).await? {
        let _ = tx.rollback().await;
        return Err(AuthError::Input.into());
    }
    let row=sqlx::query("SELECT c.challenge,c.plan_digest,c.window_key,c.expires_at,c.used_at,unixepoch() AS now,k.id AS key_id,k.public_key_sec1,k.sign_count,k.revoked_at FROM arming_challenges c JOIN hardware_keys k ON k.user_id=c.user_id WHERE c.user_id=? AND c.id=? AND c.purpose='arm' AND k.credential_id=?")
        .bind(uid).bind(input.challenge_id).bind(&credential).fetch_one(&mut *tx).await.map_err(|_|AuthError::Input)?;
    super::ensure_challenge_live(
        row.try_get("expires_at")?,
        row.try_get("used_at")?,
        row.try_get("now")?,
    )
    .map_err(|_| AuthError::Input)?;
    super::ensure_key_active(row.try_get("revoked_at")?).map_err(|_| AuthError::Input)?;
    let digest: String = row.try_get("plan_digest")?;
    let window: String = row.try_get("window_key")?;
    let challenge: Vec<u8> = row.try_get("challenge")?;
    let public_key: Vec<u8> = row.try_get("public_key_sec1")?;
    let stored_count: i64 = row.try_get("sign_count")?;
    let count = verify_assertion(
        &web.origin,
        &challenge,
        &client,
        &auth_data,
        &signature,
        &public_key,
        stored_count,
    )
    .map_err(|_| AuthError::Input)?;
    let key_id: i64 = row.try_get("key_id")?;
    let challenge_used = sqlx::query("UPDATE arming_challenges SET used_at=unixepoch() WHERE id=? AND used_at IS NULL AND expires_at>unixepoch()")
        .bind(input.challenge_id)
        .execute(&mut *tx)
        .await?;
    if challenge_used.rows_affected() != 1 {
        return Err(AuthError::Input.into());
    }
    let key_updated = sqlx::query(
        "UPDATE hardware_keys SET sign_count=? WHERE id=? AND sign_count=? AND revoked_at IS NULL",
    )
    .bind(count)
    .bind(key_id)
    .bind(stored_count)
    .execute(&mut *tx)
    .await?;
    if key_updated.rows_affected() != 1 {
        return Err(AuthError::Input.into());
    }
    let now_s: i64 = row.try_get("now")?;
    let scheduled_row = sqlx::query_as::<_, (String, Option<i64>, i64)>(
        "SELECT status, start_utc_ms, cutoff_utc_ms FROM firmware_rollouts \
         WHERE plan_digest=? AND window_key=? AND scheduled=1 \
         ORDER BY id DESC LIMIT 1",
    )
    .bind(&digest)
    .bind(&window)
    .fetch_optional(&mut *tx)
    .await?;
    let (scheduled, expires_at) = match scheduled_row {
        Some((status, start_utc_ms, cutoff_utc_ms)) => {
            if !matches!(status.as_str(), "queued" | "running" | "held") {
                return Err(AuthError::Input.into());
            }
            (
                true,
                super::scheduled_grant_expiry(now_s, start_utc_ms, cutoff_utc_ms)?,
            )
        }
        None => (false, now_s + 3600),
    };
    let grant=sqlx::query("INSERT INTO armed_grants (plan_digest,window_key,key_id,user_id,sign_count,armed_at,expires_at,assertion_client_data_json,assertion_authenticator_data,assertion_signature,assertion_credential_id,assertion_challenge) VALUES (?,?,?,?,?,unixepoch(),?,?,?,?,?,?) RETURNING id,expires_at")
        .bind(&digest).bind(&window).bind(key_id).bind(uid).bind(count).bind(expires_at).bind(&client).bind(&auth_data).bind(&signature).bind(&credential).bind(&challenge).fetch_one(&mut *tx).await?;
    let grant_id: i64 = grant.get("id");
    let proof_digest = sha2::Sha256::digest(
        [
            client.as_slice(),
            auth_data.as_slice(),
            signature.as_slice(),
        ]
        .concat(),
    );
    let mut proof_sha256 = String::with_capacity(proof_digest.len() * 2);
    for byte in proof_digest {
        const HEX: &[u8; 16] = b"0123456789abcdef";
        proof_sha256.push(char::from(HEX[usize::from(byte >> 4)]));
        proof_sha256.push(char::from(HEX[usize::from(byte & 0x0f)]));
    }
    audit(&mut tx, admin.username(), admin.request_id(), "arming.grant.issued", grant_id, json!({"plan_digest":digest,"window_key":window,"key_id":key_id,"proof_sha256":proof_sha256,"scheduled":scheduled,"expires_at":expires_at})).await?;
    audit(
        &mut tx,
        admin.username(),
        admin.request_id(),
        "arming.grant_armed",
        grant.get("id"),
        json!({"result":"accepted"}),
    )
    .await?;
    tx.commit().await?;
    Ok(Json(
        json!({"id":grant.get::<i64,_>("id"),"expires_at":grant.get::<i64,_>("expires_at")}),
    ))
}

async fn grant_status(
    State(web): State<Web>,
    Path(id): Path<i64>,
) -> Result<Json<serde_json::Value>, AuthError> {
    let row = sqlx::query("SELECT consumed_at,revoked_at,expires_at FROM armed_grants WHERE id=?")
        .bind(id)
        .fetch_optional(&web.pool)
        .await?
        .ok_or(AuthError::Input)?;
    let status = if row.get::<Option<i64>, _>("revoked_at").is_some() {
        "revoked"
    } else if row.get::<Option<i64>, _>("consumed_at").is_some() {
        "consumed"
    } else if row.get::<i64, _>("expires_at") <= jiff::Timestamp::now().as_second() {
        "expired"
    } else {
        "active"
    };
    Ok(Json(json!({"id":id,"status":status})))
}

async fn audit(
    tx: &mut sqlx::Transaction<'_, sqlx::Sqlite>,
    actor: &str,
    request: &str,
    action: &str,
    id: i64,
    detail: serde_json::Value,
) -> Result<(), sqlx::Error> {
    sqlx::query(
        "INSERT INTO audit_events(actor,request_id,action,target,detail_json) VALUES(?,?,?,?,?)",
    )
    .bind(actor)
    .bind(request)
    .bind(action)
    .bind(id.to_string())
    .bind(detail.to_string())
    .execute(&mut **tx)
    .await?;
    Ok(())
}

#[expect(
    clippy::too_many_arguments,
    reason = "Keep WebAuthn registration checks together"
)]
fn verify_registration(
    origin: &Url,
    challenge: &[u8],
    client_json: &[u8],
    authenticator_data: &[u8],
    credential_id: &[u8],
    public_key: &[u8],
    x5c: &[String],
    attestation_signature: &str,
    roots: &[x509_cert::Certificate],
) -> Result<String, ()> {
    let data: super::ClientData = serde_json::from_slice(client_json).map_err(|_| ())?;
    if data.kind != "webauthn.create"
        || data.origin != origin.origin().ascii_serialization()
        || URL_SAFE_NO_PAD.decode(data.challenge).map_err(|_| ())? != challenge
        || authenticator_data.len() < 55
    {
        return Err(());
    }
    let rp = sha2::Sha256::digest(origin.host_str().ok_or(())?.as_bytes());
    if authenticator_data[..32] != rp[..]
        || authenticator_data[32] & 0x45 != 0x45
        || authenticator_data[32] & 0x08 != 0
    {
        return Err(());
    }
    let credential_len = usize::from(u16::from_be_bytes(
        authenticator_data[53..55].try_into().map_err(|_| ())?,
    ));
    let end = 55_usize.checked_add(credential_len).ok_or(())?;
    if credential_len == 0
        || end > authenticator_data.len()
        || &authenticator_data[55..end] != credential_id
    {
        return Err(());
    }
    let attested_key = super::attestation::parse_cose_p256_key(
        &authenticator_data[end..],
        authenticator_data[32] & 0x80 != 0,
    )?;
    if attested_key.as_slice() != public_key {
        return Err(());
    }
    super::attestation::verify(
        roots,
        x5c,
        attestation_signature,
        authenticator_data,
        client_json,
        &attested_key,
    )
}

#[cfg(test)]
mod tests {
    use super::verify_registration;
    use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
    use serde_json::json;
    use sha2::{Digest, Sha256};
    use url::Url;

    #[test]
    fn registration_fails_closed_without_trusted_roots() {
        let Ok(origin) = Url::parse("https://manager.example") else {
            return;
        };
        let challenge = b"registration-challenge";
        let client = json!({"type":"webauthn.create","challenge":URL_SAFE_NO_PAD.encode(challenge),"origin":"https://manager.example"}).to_string().into_bytes();
        let mut auth = Sha256::digest(b"manager.example").to_vec();
        auth.push(0x45);
        auth.extend(0_u32.to_be_bytes());
        auth.extend([0_u8; 16]);
        auth.extend(1_u16.to_be_bytes());
        auth.push(7);
        assert!(
            verify_registration(
                &origin,
                challenge,
                &client,
                &auth,
                &[7],
                &[4; 65],
                &[],
                "",
                &[]
            )
            .is_err()
        );
    }

    #[test]
    fn registration_rejects_backup_eligible_credentials() {
        let Ok(origin) = Url::parse("https://manager.example") else {
            return;
        };
        let challenge = b"backup-eligible-challenge";
        let client = json!({"type":"webauthn.create","challenge":URL_SAFE_NO_PAD.encode(challenge),"origin":"https://manager.example"}).to_string().into_bytes();
        let mut auth = Sha256::digest(b"manager.example").to_vec();
        auth.push(0x45 | 0x08); // UP | UV | AT | BE (synced/cloud passkey)
        auth.extend(0_u32.to_be_bytes());
        auth.extend([0_u8; 16]);
        auth.extend(1_u16.to_be_bytes());
        auth.push(7);
        assert!(
            verify_registration(
                &origin,
                challenge,
                &client,
                &auth,
                &[7],
                &[4; 65],
                &[],
                "",
                &[]
            )
            .is_err()
        );
    }
}
