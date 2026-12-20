use axum::{Extension, Json, extract::State};
use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
use serde::Deserialize;
use serde_json::json;
use sqlx::{Row, SqliteConnection};
use url::Url;

use super::{Verify, Web, random_challenge, user_id, verify_assertion};
use crate::auth::{Admin, AuthError};

#[derive(Deserialize)]
#[serde(tag = "operation", rename_all = "snake_case")]
pub(super) enum KeyOperation {
    Enroll,
    Revoke { key_id: i64 },
    AllowPasskeys,
}

impl KeyOperation {
    fn scope(&self) -> String {
        match self {
            Self::Enroll => "key:enroll".into(),
            Self::Revoke { key_id } => format!("key:revoke:{key_id}"),
            Self::AllowPasskeys => "policy:allow-passkeys".into(),
        }
    }
}

pub(super) async fn key_challenge(
    State(web): State<Web>,
    Extension(admin): Extension<Admin>,
    Json(operation): Json<KeyOperation>,
) -> Result<Json<serde_json::Value>, AuthError> {
    let uid = user_id(&web.pool, admin.username()).await?;
    let credentials: Vec<Vec<u8>> = sqlx::query_scalar(
        "SELECT credential_id FROM hardware_keys WHERE revoked_at IS NULL AND dev_bench_key=0 ORDER BY id",
    )
    .fetch_all(&web.pool)
    .await?;
    if credentials.is_empty() {
        return Err(AuthError::ArmingKeyProofRequired);
    }
    let challenge = random_challenge()?;
    sqlx::query("DELETE FROM arming_challenges WHERE expires_at <= unixepoch()")
        .execute(&web.pool)
        .await?;
    // The scope separates key assertions from registration in the existing schema.
    let id: i64 = sqlx::query_scalar(
        "INSERT INTO arming_challenges (challenge,user_id,purpose,window_key,expires_at) \
         VALUES (?,?,'register',?,unixepoch()+60) RETURNING id",
    )
    .bind(&challenge)
    .bind(uid)
    .bind(operation.scope())
    .fetch_one(&web.pool)
    .await?;
    Ok(Json(json!({
        "id": id, "challenge": URL_SAFE_NO_PAD.encode(challenge), "expires_in": 60,
        "allow_credentials": credentials.into_iter().map(|c| URL_SAFE_NO_PAD.encode(c)).collect::<Vec<_>>()
    })))
}

pub(super) async fn active_key_count(tx: &mut SqliteConnection) -> Result<i64, sqlx::Error> {
    sqlx::query_scalar(
        "SELECT count(*) FROM hardware_keys WHERE revoked_at IS NULL AND dev_bench_key=0",
    )
    .fetch_one(tx)
    .await
}

pub(super) async fn authorize_key_change(
    tx: &mut SqliteConnection,
    origin: &Url,
    uid: i64,
    operation: KeyOperation,
    input: Option<Verify>,
) -> Result<(), AuthError> {
    let input = input.ok_or(AuthError::ArmingKeyProofRequired)?;
    authorize_scoped(tx, origin, uid, Scope::Key(operation), &input).await?;
    Ok(())
}

pub(super) enum Scope {
    Key(KeyOperation),
    Reveal([u8; 32]),
}

pub(super) async fn authorize_scoped(
    tx: &mut SqliteConnection,
    origin: &Url,
    uid: i64,
    scope: Scope,
    input: &Verify,
) -> Result<i64, AuthError> {
    let decode = |value: &str| {
        URL_SAFE_NO_PAD
            .decode(value)
            .map_err(|_| AuthError::ArmingKeyProofRequired)
    };
    let credential = decode(&input.credential_id)?;
    let row = sqlx::query(
        "SELECT c.challenge,k.id,k.public_key_sec1,k.sign_count,k.user_id,k.hardware_attested \
         FROM arming_challenges c JOIN hardware_keys k ON k.credential_id=? \
         WHERE c.id=? AND c.user_id=? AND c.purpose='register' AND c.window_key=? \
           AND c.used_at IS NULL AND c.expires_at>unixepoch() \
           AND k.revoked_at IS NULL AND k.dev_bench_key=0",
    )
    .bind(credential)
    .bind(input.challenge_id)
    .bind(uid)
    .bind(match &scope {
        Scope::Key(operation) => operation.scope(),
        Scope::Reveal(_) => "secret.revealed".into(),
    })
    .fetch_optional(&mut *tx)
    .await?
    .ok_or(AuthError::ArmingKeyProofRequired)?;
    let challenge: Vec<u8> = row.try_get("challenge")?;
    let auth_data = decode(&input.authenticator_data)?;
    if let Scope::Reveal(digest) = scope
        && (challenge.get(32..) != Some(digest.as_slice())
            || row.try_get::<i64, _>("user_id")? != uid
            || !row.try_get::<bool, _>("hardware_attested")?
            || auth_data
                .get(32)
                .is_none_or(|flags| flags & super::BACKUP_ELIGIBLE != 0))
    {
        return Err(AuthError::ArmingKeyProofRequired);
    }
    let public_key: Vec<u8> = row.try_get("public_key_sec1")?;
    let count = verify_assertion(
        origin,
        &challenge,
        &decode(&input.client_data_json)?,
        &auth_data,
        &decode(&input.signature)?,
        &public_key,
        row.try_get("sign_count")?,
    )
    .map_err(|_| AuthError::ArmingKeyProofRequired)?;
    let used = sqlx::query(
        "UPDATE arming_challenges SET used_at=unixepoch() WHERE id=? AND used_at IS NULL AND expires_at>unixepoch()",
    )
    .bind(input.challenge_id)
    .execute(&mut *tx)
    .await?;
    if used.rows_affected() != 1 {
        return Err(AuthError::ArmingKeyProofRequired);
    }
    let key_id: i64 = row.try_get("id")?;
    let updated = sqlx::query(
        "UPDATE hardware_keys SET sign_count=? WHERE id=? AND revoked_at IS NULL AND sign_count=?",
    )
    .bind(count)
    .bind(key_id)
    .bind(row.try_get::<i64, _>("sign_count")?)
    .execute(tx)
    .await?;
    if updated.rows_affected() != 1 {
        return Err(AuthError::ArmingKeyProofRequired);
    }
    Ok(key_id)
}
