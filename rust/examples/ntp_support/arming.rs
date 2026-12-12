use std::io;

use axum::http::Method;
use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
use p256::ecdsa::{SigningKey, signature::Signer};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

use crate::session::{Error, Session};

pub async fn arm_acceptance_job(
    session: &Session,
    job_id: i64,
    start_hour: i8,
) -> Result<(), Error> {
    let origin = url::Url::parse(&session.origin)?;
    let window_key: String = sqlx::query_scalar(
        "SELECT strftime('%Y-%m-%d', unixepoch() - CASE
             WHEN CAST(strftime('%H', 'now') AS INTEGER) < ? THEN 86400 ELSE 0 END, 'unixepoch')",
    )
    .bind(start_hour)
    .fetch_one(&session.store.database)
    .await?;
    let rp_id = origin
        .host_str()
        .ok_or_else(|| io::Error::other("Manager origin has no host"))?;
    let key = SigningKey::from_bytes((&[7_u8; 32]).into())
        .map_err(|_| io::Error::other("Acceptance key generation failed"))?;
    let credential_id = Sha256::digest(job_id.to_be_bytes()).to_vec();
    register_key(session, &key, &origin, rp_id, &credential_id).await?;
    let digest: Vec<u8> =
        sqlx::query_scalar("SELECT intent_digest FROM config_job_admission WHERE job_id = ?")
            .bind(job_id)
            .fetch_one(&session.store.database)
            .await?;
    let plan_digest = hex(&digest)?;
    let staged = session
        .json(
            Method::POST,
            "/api/arming/challenges",
            json!({"plan_digest": plan_digest, "window_key": window_key}),
            None,
        )
        .await?;
    let client_json = client_data("webauthn.get", &staged, &origin)?;
    let mut auth_data = Sha256::digest(rp_id.as_bytes()).to_vec();
    auth_data.push(0x05);
    auth_data.extend(1_u32.to_be_bytes());
    let mut signed = auth_data.clone();
    signed.extend(Sha256::digest(&client_json));
    let signature: p256::ecdsa::Signature = key.sign(&signed);
    session
        .json(
            Method::POST,
            "/api/arming/verify",
            json!({
                "challenge_id": staged["id"],
                "credential_id": URL_SAFE_NO_PAD.encode(credential_id),
                "client_data_json": URL_SAFE_NO_PAD.encode(client_json),
                "authenticator_data": URL_SAFE_NO_PAD.encode(auth_data),
                "signature": URL_SAFE_NO_PAD.encode(signature.to_der().as_bytes()),
            }),
            None,
        )
        .await?;
    Ok(())
}

async fn register_key(
    session: &Session,
    key: &SigningKey,
    origin: &url::Url,
    rp_id: &str,
    credential_id: &[u8],
) -> Result<(), Error> {
    let challenge = session
        .json(Method::POST, "/api/arming/keys/challenge", json!({}), None)
        .await?;
    let client_json = client_data("webauthn.create", &challenge, origin)?;
    let mut auth_data = Sha256::digest(rp_id.as_bytes()).to_vec();
    auth_data.push(0x45);
    auth_data.extend(0_u32.to_be_bytes());
    auth_data.extend([0_u8; 16]);
    auth_data.extend(
        u16::try_from(credential_id.len())
            .map_err(|_| io::Error::other("Credential ID is too long"))?
            .to_be_bytes(),
    );
    auth_data.extend(credential_id);
    let mut signed = auth_data.clone();
    signed.extend(Sha256::digest(&client_json));
    let signature: p256::ecdsa::Signature = key.sign(&signed);
    let public_key = key.verifying_key().to_sec1_point(false);
    session
        .json(
            Method::POST,
            "/api/arming/keys",
            json!({
                "challenge_id": challenge["id"],
                "credential_id": URL_SAFE_NO_PAD.encode(credential_id),
                "public_key_sec1": URL_SAFE_NO_PAD.encode(public_key.as_bytes()),
                "client_data_json": URL_SAFE_NO_PAD.encode(&client_json),
                "authenticator_data": URL_SAFE_NO_PAD.encode(&auth_data),
                "signature": URL_SAFE_NO_PAD.encode(signature.to_der().as_bytes()),
                "aaguid": "00000000-0000-0000-0000-000000000000",
                "attestation_format": "acceptance",
                "label": "Acceptance test key",
            }),
            None,
        )
        .await?;
    Ok(())
}

fn client_data(kind: &str, challenge: &Value, origin: &url::Url) -> Result<Vec<u8>, Error> {
    Ok(serde_json::to_vec(&json!({
        "type": kind,
        "challenge": challenge["challenge"],
        "origin": origin.origin().ascii_serialization(),
    }))?)
}

fn hex(bytes: &[u8]) -> Result<String, std::fmt::Error> {
    let mut output = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        use std::fmt::Write as _;
        write!(&mut output, "{byte:02x}")?;
    }
    Ok(output)
}
