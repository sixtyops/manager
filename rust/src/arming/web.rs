use axum::{
    Json, Router,
    extract::{Path, State},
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
    auth::{Admin, AuthError},
};

#[derive(Clone)]
struct Web {
    pool: SqlitePool,
    origin: Url,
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
    signature: Option<String>,
    aaguid: Option<String>,
    attestation_format: Option<String>,
    label: String,
}
#[derive(Deserialize)]
struct Verify {
    challenge_id: i64,
    credential_id: String,
    client_data_json: String,
    authenticator_data: String,
    signature: String,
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

pub(crate) fn admin_router(pool: SqlitePool, origin: &Url) -> Router {
    let web = Web {
        pool,
        origin: origin.clone(),
    };
    Router::new()
        .route("/api/arming/keys/challenge", post(register_challenge))
        .route("/api/arming/keys", post(register).get(list_keys))
        .route("/api/arming/keys/{id}", delete(revoke))
        .route("/api/arming/verify", post(verify))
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
    sqlx::query_scalar("SELECT id FROM users WHERE username=? COLLATE NOCASE AND enabled=1")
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
) -> Result<Json<Key>, AuthError> {
    let credential = URL_SAFE_NO_PAD
        .decode(input.credential_id)
        .map_err(|_| AuthError::Input)?;
    let public_key = URL_SAFE_NO_PAD
        .decode(input.public_key_sec1)
        .map_err(|_| AuthError::Input)?;
    if public_key.len() != 65 || public_key.first() != Some(&4) {
        return Err(AuthError::Input);
    }
    VerifyingKey::from_sec1_bytes(&public_key).map_err(|_| AuthError::Input)?;
    let client_json = URL_SAFE_NO_PAD
        .decode(input.client_data_json)
        .map_err(|_| AuthError::Input)?;
    let auth_data = URL_SAFE_NO_PAD
        .decode(input.authenticator_data)
        .map_err(|_| AuthError::Input)?;
    let signature = URL_SAFE_NO_PAD
        .decode(input.signature.ok_or(AuthError::Input)?)
        .map_err(|_| AuthError::Input)?;
    if input.label.trim().is_empty() || input.label.len() > 120 {
        return Err(AuthError::Input);
    }
    if credential.is_empty() || credential.len() > 1024 {
        return Err(AuthError::Input);
    }
    let id = user_id(&web.pool, admin.username()).await?;
    let mut tx = web.pool.begin().await?;
    let row=sqlx::query("SELECT challenge,expires_at,used_at,unixepoch() AS now FROM arming_challenges WHERE id=? AND user_id=? AND purpose='register'")
        .bind(input.challenge_id).bind(id).fetch_optional(&mut *tx).await?.ok_or(AuthError::Input)?;
    let challenge: Vec<u8> = row.try_get("challenge")?;
    super::ensure_challenge_live(
        row.try_get("expires_at")?,
        row.try_get("used_at")?,
        row.try_get("now")?,
    )
    .map_err(|_| AuthError::Input)?;
    verify_registration(
        &web.origin,
        &challenge,
        &client_json,
        &auth_data,
        &signature,
        &credential,
        &public_key,
    )
    .map_err(|()| AuthError::Input)?;
    let used=sqlx::query("UPDATE arming_challenges SET used_at=unixepoch() WHERE id=? AND used_at IS NULL AND expires_at>unixepoch()")
        .bind(input.challenge_id).execute(&mut *tx).await?;
    if used.rows_affected() != 1 {
        return Err(AuthError::Input);
    }
    let key = sqlx::query("INSERT INTO hardware_keys (user_id,credential_id,public_key_sec1,label) VALUES (?,?,?,?) RETURNING id,registered_at,revoked_at")
        .bind(id).bind(credential).bind(public_key).bind(&input.label).fetch_one(&mut *tx).await?;
    audit(
        &mut tx,
        admin.username(),
        admin.request_id(),
        "arming.key_registered",
        key.get("id"),
        json!({"result":"accepted", "aaguid":input.aaguid, "attestation_format":input.attestation_format}),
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
) -> Result<Json<serde_json::Value>, AuthError> {
    let mut tx = web.pool.begin().await?;
    let updated = sqlx::query(
        "UPDATE hardware_keys SET revoked_at=unixepoch() WHERE id=? AND revoked_at IS NULL",
    )
    .bind(id)
    .execute(&mut *tx)
    .await?;
    if updated.rows_affected() == 0 {
        return Err(AuthError::Input);
    }
    sqlx::query("UPDATE armed_grants SET revoked_at=unixepoch() WHERE key_id=? AND consumed_at IS NULL AND revoked_at IS NULL").bind(id).execute(&mut *tx).await?;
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
    Json(input): Json<Stage>,
) -> Result<Json<serde_json::Value>, AuthError> {
    if !valid_digest(&input.plan_digest)
        || input.window_key.is_empty()
        || input.window_key.len() > 200
    {
        return Err(AuthError::Input);
    }
    let challenge = random_challenge()?;
    let id:i64=sqlx::query_scalar("INSERT INTO arming_challenges (challenge,user_id,purpose,plan_digest,window_key,expires_at) VALUES (?,coalesce((SELECT user_id FROM hardware_keys WHERE revoked_at IS NULL ORDER BY id LIMIT 1),(SELECT id FROM users WHERE role='admin' AND enabled=1 ORDER BY id LIMIT 1)),'arm',?,?,unixepoch()+120) RETURNING id")
        .bind(&challenge).bind(input.plan_digest).bind(input.window_key).fetch_one(&pool).await?;
    Ok(Json(
        json!({"id":id,"challenge":URL_SAFE_NO_PAD.encode(challenge),"expires_in":120}),
    ))
}

async fn consume(
    State(web): State<Web>,
    axum::Extension(admin): axum::Extension<Admin>,
    Json(input): Json<Consume>,
) -> Result<Json<serde_json::Value>, AuthError> {
    let mut tx = web.pool.begin_with("BEGIN IMMEDIATE").await?;
    let id = sqlx::query_scalar::<_, i64>("SELECT id FROM armed_grants WHERE plan_digest=? AND window_key=? AND consumed_at IS NULL AND revoked_at IS NULL AND expires_at>unixepoch() ORDER BY armed_at DESC LIMIT 1")
        .bind(&input.plan_digest).bind(&input.window_key).fetch_optional(&mut *tx).await?.ok_or(AuthError::Input)?;
    let changed=sqlx::query("UPDATE armed_grants SET consumed_at=unixepoch() WHERE id=? AND consumed_at IS NULL AND revoked_at IS NULL AND expires_at>unixepoch()")
        .bind(id).execute(&mut *tx).await?;
    if changed.rows_affected() != 1 {
        return Err(AuthError::Input);
    }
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

async fn verify(
    State(web): State<Web>,
    admin: axum::Extension<Admin>,
    Json(input): Json<Verify>,
) -> Result<Json<serde_json::Value>, AuthError> {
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
    let mut tx = web.pool.begin().await?;
    let row=sqlx::query("SELECT c.challenge,c.plan_digest,c.window_key,c.expires_at,c.used_at,unixepoch() AS now,k.id AS key_id,k.public_key_sec1,k.sign_count,k.revoked_at FROM arming_challenges c JOIN hardware_keys k ON k.user_id=c.user_id WHERE c.id=? AND c.user_id=? AND c.purpose='arm' AND k.credential_id=?")
        .bind(input.challenge_id).bind(uid).bind(credential).fetch_one(&mut *tx).await.map_err(|_|AuthError::Input)?;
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
        return Err(AuthError::Input);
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
        return Err(AuthError::Input);
    }
    let grant=sqlx::query("INSERT INTO armed_grants (plan_digest,window_key,key_id,user_id,sign_count,armed_at,expires_at) VALUES (?,?,?,?,?,unixepoch(),unixepoch()+3600) RETURNING id,expires_at")
        .bind(digest).bind(window).bind(key_id).bind(uid).bind(count).fetch_one(&mut *tx).await?;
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

fn verify_registration(
    origin: &Url,
    challenge: &[u8],
    client_json: &[u8],
    authenticator_data: &[u8],
    signature: &[u8],
    credential_id: &[u8],
    public_key: &[u8],
) -> Result<(), ()> {
    let data: super::ClientData = serde_json::from_slice(client_json).map_err(|_| ())?;
    if data.kind != "webauthn.create"
        || data.origin != origin.origin().ascii_serialization()
        || URL_SAFE_NO_PAD.decode(data.challenge).map_err(|_| ())? != challenge
        || authenticator_data.len() < 55
        || signature.is_empty()
    {
        return Err(());
    }
    let rp = sha2::Sha256::digest(origin.host_str().ok_or(())?.as_bytes());
    if authenticator_data[..32] != rp[..] || authenticator_data[32] & 0x45 != 0x45 {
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
    let key = VerifyingKey::from_sec1_bytes(public_key).map_err(|_| ())?;
    let signature = p256::ecdsa::Signature::from_der(signature)
        .or_else(|_| p256::ecdsa::Signature::from_slice(signature))
        .map_err(|_| ())?;
    let mut signed = authenticator_data.to_vec();
    signed.extend(sha2::Sha256::digest(client_json));
    p256::ecdsa::signature::Verifier::verify(&key, &signed, &signature).map_err(|_| ())?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::verify_registration;
    use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
    use p256::ecdsa::{SigningKey, signature::Signer};
    use serde_json::json;
    use sha2::{Digest, Sha256};
    use url::Url;

    type Registration = (Url, Vec<u8>, Vec<u8>, Vec<u8>, Vec<u8>, Vec<u8>);

    fn registration(flags: u8) -> Option<Registration> {
        let origin = Url::parse("https://manager.example").ok()?;
        let challenge = b"registration-challenge".to_vec();
        let credential = b"credential-id".to_vec();
        let key = SigningKey::from_bytes((&[7_u8; 32]).into()).ok()?;
        let client = json!({"type":"webauthn.create","challenge":URL_SAFE_NO_PAD.encode(&challenge),"origin":"https://manager.example"}).to_string().into_bytes();
        let mut auth = Sha256::digest(b"manager.example").to_vec();
        auth.push(flags);
        auth.extend(0_u32.to_be_bytes());
        auth.extend([0_u8; 16]);
        auth.extend(u16::try_from(credential.len()).ok()?.to_be_bytes());
        auth.extend(&credential);
        let mut signed = auth.clone();
        signed.extend(Sha256::digest(&client));
        let signature: p256::ecdsa::Signature = key.sign(&signed);
        Some((
            origin,
            challenge,
            client,
            auth,
            signature.to_der().as_bytes().to_vec(),
            credential,
        ))
    }

    #[test]
    fn accepts_signed_registration_with_attested_credential_id() {
        let Some((origin, challenge, client, auth, signature, credential)) = registration(0x45)
        else {
            return;
        };
        let Ok(key) = SigningKey::from_bytes((&[7_u8; 32]).into()) else {
            return;
        };
        assert!(
            verify_registration(
                &origin,
                &challenge,
                &client,
                &auth,
                &signature,
                &credential,
                key.verifying_key().to_sec1_point(false).as_bytes()
            )
            .is_ok()
        );
    }

    #[test]
    fn rejects_missing_or_tampered_registration_signature() {
        let Some((origin, challenge, client, auth, signature, credential)) = registration(0x45)
        else {
            return;
        };
        let Ok(key) = SigningKey::from_bytes((&[7_u8; 32]).into()) else {
            return;
        };
        let public = key.verifying_key().to_sec1_point(false);
        assert!(
            verify_registration(
                &origin,
                &challenge,
                &client,
                &auth,
                &[],
                &credential,
                public.as_bytes()
            )
            .is_err()
        );
        let mut tampered = signature;
        tampered[0] ^= 1;
        assert!(
            verify_registration(
                &origin,
                &challenge,
                &client,
                &auth,
                &tampered,
                &credential,
                public.as_bytes()
            )
            .is_err()
        );
    }

    #[test]
    fn rejects_registration_without_attested_presence_and_verification_flags() {
        for flags in [0x44, 0x41, 0x05] {
            let Some((origin, challenge, client, auth, signature, credential)) =
                registration(flags)
            else {
                return;
            };
            let Ok(key) = SigningKey::from_bytes((&[7_u8; 32]).into()) else {
                return;
            };
            assert!(
                verify_registration(
                    &origin,
                    &challenge,
                    &client,
                    &auth,
                    &signature,
                    &credential,
                    key.verifying_key().to_sec1_point(false).as_bytes()
                )
                .is_err()
            );
        }
    }
}
