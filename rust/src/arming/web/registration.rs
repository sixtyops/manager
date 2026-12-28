use axum::{Json, extract::State};
use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
use serde::Deserialize;
use serde_json::json;
use sha2::Digest;
use sqlx::Row;
use url::Url;

use super::{
    Key, KeyOperation, Verify, Web, WebError, active_key_count, audit, authorize_key_change,
    has_enrolled_key, random_challenge, user_id,
};
use crate::{
    arming::{
        BACKUP_ELIGIBLE, ClientData, DEV_BENCH_USERNAME, attestation, bench_audit,
        ensure_challenge_live, require_hardware_key, valid_backup_flags,
    },
    auth::{Admin, AuthError},
};

#[derive(Deserialize)]
pub(super) struct Register {
    challenge_id: i64,
    credential_id: String,
    public_key_sec1: String,
    client_data_json: String,
    authenticator_data: String,
    #[serde(default)]
    attestation_x5c: Vec<String>,
    #[serde(default)]
    attestation_signature: String,
    attestation_format: Option<String>,
    label: String,
    #[serde(default)]
    dev_bench_key: bool,
    assertion: Option<Verify>,
}

pub(super) async fn register_challenge(
    State(web): State<Web>,
    admin: axum::Extension<Admin>,
) -> Result<Json<serde_json::Value>, AuthError> {
    let challenge = random_challenge()?;
    let id = user_id(&web.pool, admin.username()).await?;
    let mut tx = web.pool.begin_with("BEGIN IMMEDIATE").await?;
    let require_hardware_key = require_hardware_key(&mut tx).await?;
    let active_key_count = active_key_count(&mut tx).await?;
    sqlx::query("DELETE FROM arming_challenges WHERE expires_at <= unixepoch()")
        .execute(&mut *tx)
        .await?;
    let inserted: i64 = sqlx::query_scalar("INSERT INTO arming_challenges (challenge,user_id,purpose,expires_at) VALUES (?,?,'register',unixepoch()+120) RETURNING id")
        .bind(&challenge).bind(id).fetch_one(&mut *tx).await?;
    tx.commit().await?;
    Ok(Json(
        json!({"id":inserted, "challenge": URL_SAFE_NO_PAD.encode(challenge), "expires_in":120,
            "require_hardware_key":require_hardware_key, "active_key_count":active_key_count}),
    ))
}

pub(super) async fn register(
    State(web): State<Web>,
    admin: axum::Extension<Admin>,
    Json(input): Json<Register>,
) -> Result<Json<Key>, WebError> {
    let credential = URL_SAFE_NO_PAD
        .decode(&input.credential_id)
        .map_err(|_| AuthError::Input)?;
    let public_key = URL_SAFE_NO_PAD
        .decode(&input.public_key_sec1)
        .map_err(|_| AuthError::Input)?;
    let client_json = URL_SAFE_NO_PAD
        .decode(&input.client_data_json)
        .map_err(|_| AuthError::Input)?;
    let auth_data = URL_SAFE_NO_PAD
        .decode(&input.authenticator_data)
        .map_err(|_| AuthError::Input)?;
    if input.label.trim().is_empty() || input.label.len() > 120 {
        return Err(AuthError::Input.into());
    }
    if credential.is_empty() || credential.len() > 1024 {
        return Err(AuthError::Input.into());
    }
    let id = user_id(&web.pool, admin.username()).await?;
    let mut tx = web.pool.begin_with("BEGIN IMMEDIATE").await?;
    let hardware_required = require_hardware_key(&mut tx).await?;
    let row=sqlx::query("SELECT challenge,expires_at,used_at,unixepoch() AS now FROM arming_challenges WHERE id=? AND user_id=? AND purpose='register' AND window_key IS NULL")
        .bind(input.challenge_id).bind(id).fetch_optional(&mut *tx).await?.ok_or(AuthError::Input)?;
    let challenge: Vec<u8> = row.try_get("challenge")?;
    ensure_challenge_live(
        row.try_get("expires_at")?,
        row.try_get("used_at")?,
        row.try_get("now")?,
    )
    .map_err(|_| AuthError::Input)?;
    let sign_count = verify_registration(
        &web.origin,
        &challenge,
        &client_json,
        &auth_data,
        &credential,
        &public_key,
        hardware_required,
    )
    .map_err(|()| AuthError::Input)?;
    if input.dev_bench_key
        && (!web.allow_dev_bench_key
            || !admin.username().eq_ignore_ascii_case(DEV_BENCH_USERNAME)
            || input.attestation_format.as_deref() != Some("none")
            || !input.attestation_x5c.is_empty()
            || !input.attestation_signature.is_empty()
            || sign_count != 0
            || auth_data[32] != 0x45)
    {
        return Err(AuthError::Input.into());
    }
    let fingerprint = input.attestation(
        &web,
        &auth_data,
        &client_json,
        &public_key,
        hardware_required && !input.dev_bench_key,
    )?;
    let hardware_attested = fingerprint.is_some();
    if has_enrolled_key(&mut tx).await? {
        authorize_key_change(
            &mut tx,
            &web.origin,
            id,
            KeyOperation::Enroll,
            input.assertion,
        )
        .await?;
    }
    let used=sqlx::query("UPDATE arming_challenges SET used_at=unixepoch() WHERE id=? AND used_at IS NULL AND expires_at>unixepoch()")
        .bind(input.challenge_id).execute(&mut *tx).await?;
    if used.rows_affected() != 1 {
        return Err(AuthError::Input.into());
    }
    let key = sqlx::query("INSERT INTO hardware_keys (user_id,credential_id,public_key_sec1,label,sign_count,hardware_attested,dev_bench_key) VALUES (?,?,?,?,?,?,?) RETURNING id,registered_at")
        .bind(id).bind(credential).bind(public_key).bind(&input.label).bind(sign_count).bind(hardware_attested).bind(input.dev_bench_key).fetch_one(&mut *tx).await?;
    audit(
        &mut tx,
        admin.username(),
        admin.request_id(),
        "arming.key_registered",
        key.get("id"),
        bench_audit(json!({"result":"accepted", "aaguid":auth_data.get(37..53).map(|v| URL_SAFE_NO_PAD.encode(v)), "attestation_format":input.attestation_format, "attestation_certificate_sha256":fingerprint}), input.dev_bench_key),
    )
    .await?;
    tx.commit().await?;
    Ok(Json(Key {
        id: key.get("id"),
        label: input.label,
        registered_at: key.get("registered_at"),
        revoked_at: None,
        hardware_attested,
        dev_bench_credential_hex: None,
    }))
}

impl Register {
    fn attestation(
        &self,
        web: &Web,
        auth_data: &[u8],
        client_json: &[u8],
        public_key: &[u8],
        hardware_required: bool,
    ) -> Result<Option<String>, AuthError> {
        let fingerprint = match self.attestation_format.as_deref() {
            Some("packed") if auth_data[32] & BACKUP_ELIGIBLE == 0 => attestation::verify(
                &web.roots,
                &self.attestation_x5c,
                &self.attestation_signature,
                auth_data,
                client_json,
                public_key,
            )
            .ok(),
            Some(
                "none" | "packed" | "tpm" | "android-key" | "android-safetynet" | "fido-u2f"
                | "apple",
            ) => None,
            _ => return Err(AuthError::Input),
        };
        if hardware_required && fingerprint.is_none() {
            if self.attestation_format.as_deref() == Some("packed") && web.roots.is_empty() {
                return Err(AuthError::AttestationRootsUnconfigured);
            }
            return Err(AuthError::Input);
        }
        Ok(fingerprint)
    }
}

fn verify_registration(
    origin: &Url,
    challenge: &[u8],
    client_json: &[u8],
    authenticator_data: &[u8],
    credential_id: &[u8],
    public_key: &[u8],
    hardware_required: bool,
) -> Result<i64, ()> {
    let data: ClientData = serde_json::from_slice(client_json).map_err(|_| ())?;
    if data.kind != "webauthn.create"
        || data.cross_origin
        || data.origin != origin.origin().ascii_serialization()
        || URL_SAFE_NO_PAD.decode(data.challenge).map_err(|_| ())? != challenge
        || authenticator_data.len() < 55
    {
        return Err(());
    }
    let rp = sha2::Sha256::digest(origin.host_str().ok_or(())?.as_bytes());
    if authenticator_data[..32] != rp[..]
        || authenticator_data[32] & 0x45 != 0x45
        || !valid_backup_flags(authenticator_data[32])
        || (hardware_required && authenticator_data[32] & BACKUP_ELIGIBLE != 0)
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
    let attested_key = attestation::parse_cose_p256_key(
        &authenticator_data[end..],
        authenticator_data[32] & 0x80 != 0,
    )?;
    if attested_key.as_slice() != public_key {
        return Err(());
    }
    Ok(i64::from(u32::from_be_bytes(
        authenticator_data[33..37].try_into().map_err(|_| ())?,
    )))
}
