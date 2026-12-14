use std::{
    io,
    str::FromStr,
    time::{Duration, SystemTime},
};

use axum::http::Method;
use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
use p256::ecdsa::{SigningKey, signature::Signer};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use x509_cert::{
    Certificate, TbsCertificate,
    certificate::Version,
    der::{
        Any, Encode,
        asn1::{BitString, ObjectIdentifier, OctetString},
    },
    ext::{Extension, pkix::constraints::BasicConstraints},
    name::Name,
    serial_number::SerialNumber,
    spki::{AlgorithmIdentifierOwned, SubjectPublicKeyInfoOwned},
    time::{Time, Validity},
};

use crate::session::{Error, Session};

const ACCEPTANCE_ROOT_KEY: [u8; 32] = [11_u8; 32];
const ACCEPTANCE_ATTESTATION_KEY: [u8; 32] = [13_u8; 32];
const ACCEPTANCE_ROOT_SUBJECT: &str = "CN=Acceptance FIDO Root";
const ACCEPTANCE_LEAF_SUBJECT: &str = "CN=Acceptance FIDO Attestation";

pub fn acceptance_root() -> Result<Certificate, Error> {
    let root_key = SigningKey::from_bytes((&ACCEPTANCE_ROOT_KEY).into())
        .map_err(|_| io::Error::other("Acceptance root key generation failed"))?;
    build_certificate(
        &root_key,
        &root_key,
        ACCEPTANCE_ROOT_SUBJECT,
        ACCEPTANCE_ROOT_SUBJECT,
        true,
        1,
    )
}

fn build_certificate(
    issuer_key: &SigningKey,
    subject_key: &SigningKey,
    issuer_dn: &str,
    subject_dn: &str,
    is_ca: bool,
    serial: u8,
) -> Result<Certificate, Error> {
    let ecdsa_sha256 = AlgorithmIdentifierOwned {
        oid: ObjectIdentifier::new("1.2.840.10045.4.3.2")?,
        parameters: None,
    };
    let spki = SubjectPublicKeyInfoOwned {
        algorithm: AlgorithmIdentifierOwned {
            oid: ObjectIdentifier::new("1.2.840.10045.2.1")?,
            parameters: Some(Any::encode_from(&ObjectIdentifier::new(
                "1.2.840.10045.3.1.7",
            )?)?),
        },
        subject_public_key: BitString::from_bytes(
            subject_key.verifying_key().to_sec1_point(false).as_bytes(),
        )?,
    };
    let now = SystemTime::now();
    let not_before = now
        .checked_sub(Duration::from_secs(60))
        .ok_or_else(|| io::Error::other("Certificate validity start underflow"))?;
    let not_after = now
        .checked_add(Duration::from_secs(3600))
        .ok_or_else(|| io::Error::other("Certificate validity end overflow"))?;
    let basic_constraints = BasicConstraints {
        ca: is_ca,
        path_len_constraint: None,
    }
    .to_der()?;
    let tbs = TbsCertificate {
        version: Version::V3,
        serial_number: SerialNumber::new(&[serial])?,
        signature: ecdsa_sha256.clone(),
        issuer: Name::from_str(issuer_dn)?,
        validity: Validity {
            not_before: Time::try_from(not_before)?,
            not_after: Time::try_from(not_after)?,
        },
        subject: Name::from_str(subject_dn)?,
        subject_public_key_info: spki,
        issuer_unique_id: None,
        subject_unique_id: None,
        extensions: Some(vec![Extension {
            extn_id: ObjectIdentifier::new("2.5.29.19")?,
            critical: true,
            extn_value: OctetString::new(basic_constraints)?,
        }]),
    };
    let signature: p256::ecdsa::Signature = issuer_key.sign(&tbs.to_der()?);
    Ok(Certificate {
        tbs_certificate: tbs,
        signature_algorithm: ecdsa_sha256,
        signature: BitString::from_bytes(signature.to_der().as_bytes())?,
    })
}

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
    let (credential_id, sign_count) = acceptance_credential(session, &key, &origin, rp_id).await?;
    let next_count = sign_count
        .checked_add(1)
        .ok_or_else(|| io::Error::other("Acceptance key counter exhausted"))?;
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
    auth_data.extend(next_count.to_be_bytes());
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

async fn acceptance_credential(
    session: &Session,
    key: &SigningKey,
    origin: &url::Url,
    rp_id: &str,
) -> Result<(Vec<u8>, u32), Error> {
    let public_key = key.verifying_key().to_sec1_point(false);
    let enrolled: Option<(Vec<u8>, u32)> = sqlx::query_as(
        "SELECT credential_id, sign_count FROM hardware_keys
         WHERE public_key_sec1 = ? AND revoked_at IS NULL ORDER BY id LIMIT 1",
    )
    .bind(public_key.as_bytes())
    .fetch_optional(&session.store.database)
    .await?;
    if let Some(credential) = enrolled {
        return Ok(credential);
    }

    let credential_id = Sha256::digest(public_key.as_bytes()).to_vec();
    register_key(session, key, origin, rp_id, &credential_id).await?;
    Ok((credential_id, 0))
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
    let public_key = key.verifying_key().to_sec1_point(false);
    let public_bytes = public_key.as_bytes();
    auth_data.extend(credential_id);
    // Canonical CTAP2 COSE_Key (ES256 / P-256): {1: 2, 3: -7, -1: 1, -2: x, -3: y}
    auth_data.extend([0xa5, 0x01, 0x02, 0x03, 0x26, 0x20, 0x01, 0x21, 0x58, 0x20]);
    auth_data.extend(&public_bytes[1..33]);
    auth_data.extend([0x22, 0x58, 0x20]);
    auth_data.extend(&public_bytes[33..65]);
    let mut signed = auth_data.clone();
    signed.extend(Sha256::digest(&client_json));
    let root_key = SigningKey::from_bytes((&ACCEPTANCE_ROOT_KEY).into())
        .map_err(|_| io::Error::other("Acceptance root key generation failed"))?;
    let attestation_key = SigningKey::from_bytes((&ACCEPTANCE_ATTESTATION_KEY).into())
        .map_err(|_| io::Error::other("Acceptance attestation key generation failed"))?;
    let leaf = build_certificate(
        &root_key,
        &attestation_key,
        ACCEPTANCE_ROOT_SUBJECT,
        ACCEPTANCE_LEAF_SUBJECT,
        false,
        2,
    )?;
    let attestation_signature: p256::ecdsa::Signature = attestation_key.sign(&signed);
    session
        .json(
            Method::POST,
            "/api/arming/keys",
            json!({
                "challenge_id": challenge["id"],
                "credential_id": URL_SAFE_NO_PAD.encode(credential_id),
                "public_key_sec1": URL_SAFE_NO_PAD.encode(public_bytes),
                "client_data_json": URL_SAFE_NO_PAD.encode(&client_json),
                "authenticator_data": URL_SAFE_NO_PAD.encode(&auth_data),
                "attestation_x5c": [URL_SAFE_NO_PAD.encode(leaf.to_der()?)],
                "attestation_signature": URL_SAFE_NO_PAD.encode(attestation_signature.to_der().as_bytes()),
                "attestation_format": "packed",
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
