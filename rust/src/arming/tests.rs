use std::{
    str::FromStr,
    time::{Duration, SystemTime},
};

use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
use p256::ecdsa::{SigningKey, signature::Signer};
use serde_json::json;
use sha2::{Digest, Sha256};
use url::Url;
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

use crate::bootstrap::connectors::AuditSinkStatus;

use super::{
    ArmingError, ensure_challenge_live, ensure_key_active, valid_digest, verify_assertion,
};

fn build_test_cert(
    issuer_key: &SigningKey,
    subject_key: &SigningKey,
    issuer_dn: &str,
    subject_dn: &str,
    is_ca: bool,
    not_before: SystemTime,
    not_after: SystemTime,
) -> Option<Certificate> {
    let ecdsa_sha256 = AlgorithmIdentifierOwned {
        oid: ObjectIdentifier::new("1.2.840.10045.4.3.2").ok()?,
        parameters: None,
    };
    let spki = SubjectPublicKeyInfoOwned {
        algorithm: AlgorithmIdentifierOwned {
            oid: ObjectIdentifier::new("1.2.840.10045.2.1").ok()?,
            parameters: Some(
                Any::encode_from(&ObjectIdentifier::new("1.2.840.10045.3.1.7").ok()?).ok()?,
            ),
        },
        subject_public_key: BitString::from_bytes(
            subject_key.verifying_key().to_sec1_point(false).as_bytes(),
        )
        .ok()?,
    };
    let bc = BasicConstraints {
        ca: is_ca,
        path_len_constraint: None,
    }
    .to_der()
    .ok()?;
    let tbs = TbsCertificate {
        version: Version::V3,
        serial_number: SerialNumber::new(&[1]).ok()?,
        signature: ecdsa_sha256.clone(),
        issuer: Name::from_str(issuer_dn).ok()?,
        validity: Validity {
            not_before: Time::try_from(not_before).ok()?,
            not_after: Time::try_from(not_after).ok()?,
        },
        subject: Name::from_str(subject_dn).ok()?,
        subject_public_key_info: spki,
        issuer_unique_id: None,
        subject_unique_id: None,
        extensions: Some(vec![Extension {
            extn_id: ObjectIdentifier::new("2.5.29.19").ok()?,
            critical: true,
            extn_value: OctetString::new(bc).ok()?,
        }]),
    };
    let sig: p256::ecdsa::Signature = issuer_key.sign(&tbs.to_der().ok()?);
    Some(Certificate {
        tbs_certificate: tbs,
        signature_algorithm: ecdsa_sha256,
        signature: BitString::from_bytes(sig.to_der().as_bytes()).ok()?,
    })
}

#[test]
fn hardware_attestation_fails_closed_without_trusted_roots() {
    assert!(
        super::attestation::verify(&[], &[String::from("not-a-certificate")], "", &[], &[], &[])
            .is_err()
    );
}

struct AttestationFixture {
    root: Certificate,
    root_key: SigningKey,
    att_key: SigningKey,
    cred_key: SigningKey,
    auth: &'static [u8],
    client: &'static [u8],
    sig_b64: String,
    before: SystemTime,
    after: SystemTime,
}

fn attestation_fixture() -> Result<AttestationFixture, &'static str> {
    let now = SystemTime::now();
    let before = now.checked_sub(Duration::from_secs(60)).ok_or("before")?;
    let after = now.checked_add(Duration::from_secs(3600)).ok_or("after")?;
    let root_key = SigningKey::from_bytes((&[11u8; 32]).into()).map_err(|_| "root_key")?;
    let att_key = SigningKey::from_bytes((&[13u8; 32]).into()).map_err(|_| "att_key")?;
    let cred_key = SigningKey::from_bytes((&[14u8; 32]).into()).map_err(|_| "cred_key")?;
    let root = build_test_cert(
        &root_key,
        &root_key,
        "CN=Test FIDO Root",
        "CN=Test FIDO Root",
        true,
        before,
        after,
    )
    .ok_or("root cert")?;
    let auth = b"auth-data-bytes";
    let client = b"{\"type\":\"webauthn.create\"}";
    let mut signed = auth.to_vec();
    signed.extend(Sha256::digest(client));
    let sig: p256::ecdsa::Signature = att_key.sign(&signed);
    Ok(AttestationFixture {
        root,
        root_key,
        att_key,
        cred_key,
        auth,
        client,
        sig_b64: URL_SAFE_NO_PAD.encode(sig.to_der().as_bytes()),
        before,
        after,
    })
}

#[test]
fn hardware_attestation_accepts_trusted_chain_and_rejects_self_attestation()
-> Result<(), &'static str> {
    let fx = attestation_fixture()?;
    let leaf = build_test_cert(
        &fx.root_key,
        &fx.att_key,
        "CN=Test FIDO Root",
        "CN=Test FIDO Leaf",
        false,
        fx.before,
        fx.after,
    )
    .ok_or("leaf cert")?;
    let leaf_der = leaf.to_der().map_err(|_| "leaf der")?;
    let cred_pub = fx.cred_key.verifying_key().to_sec1_point(false);

    let ok = super::attestation::verify(
        std::slice::from_ref(&fx.root),
        &[URL_SAFE_NO_PAD.encode(&leaf_der)],
        &fx.sig_b64,
        fx.auth,
        fx.client,
        cred_pub.as_bytes(),
    );
    assert!(ok.as_ref().is_ok_and(|fp| fp.len() == 64));

    let att_pub = fx.att_key.verifying_key().to_sec1_point(false);
    assert!(
        super::attestation::verify(
            std::slice::from_ref(&fx.root),
            &[URL_SAFE_NO_PAD.encode(&leaf_der)],
            &fx.sig_b64,
            fx.auth,
            fx.client,
            att_pub.as_bytes(),
        )
        .is_err()
    );
    Ok(())
}

#[test]
fn hardware_attestation_rejects_untrusted_expired_and_ca_leaves() -> Result<(), &'static str> {
    let fx = attestation_fixture()?;
    let cred_pub = fx.cred_key.verifying_key().to_sec1_point(false);
    let other_root_key =
        SigningKey::from_bytes((&[12u8; 32]).into()).map_err(|_| "other_root_key")?;
    let expired_start = fx
        .before
        .checked_sub(Duration::from_secs(7200))
        .ok_or("expired_start")?;

    let bad_leaves = [
        build_test_cert(
            &other_root_key,
            &fx.att_key,
            "CN=Other FIDO Root",
            "CN=Test FIDO Leaf",
            false,
            fx.before,
            fx.after,
        )
        .ok_or("untrusted leaf")?,
        build_test_cert(
            &fx.root_key,
            &fx.att_key,
            "CN=Test FIDO Root",
            "CN=Expired Leaf",
            false,
            expired_start,
            fx.before,
        )
        .ok_or("expired leaf")?,
        build_test_cert(
            &fx.root_key,
            &fx.att_key,
            "CN=Test FIDO Root",
            "CN=CA Leaf",
            true,
            fx.before,
            fx.after,
        )
        .ok_or("ca leaf")?,
    ];
    for leaf in bad_leaves {
        let der = leaf.to_der().map_err(|_| "bad leaf der")?;
        assert!(
            super::attestation::verify(
                std::slice::from_ref(&fx.root),
                &[URL_SAFE_NO_PAD.encode(der)],
                &fx.sig_b64,
                fx.auth,
                fx.client,
                cred_pub.as_bytes(),
            )
            .is_err()
        );
    }
    Ok(())
}

#[test]
fn parses_cose_p256_key_and_rejects_mismatched_or_malformed_cbor() -> Result<(), &'static str> {
    let key = SigningKey::from_bytes((&[15u8; 32]).into()).map_err(|_| "key")?;
    let sec1 = key.verifying_key().to_sec1_point(false);
    let bytes = sec1.as_bytes();
    let mut cose = vec![0xa5, 0x01, 0x02, 0x03, 0x26, 0x20, 0x01, 0x21, 0x58, 0x20];
    cose.extend_from_slice(&bytes[1..33]);
    cose.extend_from_slice(&[0x22, 0x58, 0x20]);
    cose.extend_from_slice(&bytes[33..65]);

    assert_eq!(
        super::attestation::parse_cose_p256_key(&cose, false).ok(),
        Some(bytes.try_into().map_err(|_| "sec1 len")?)
    );
    let mut with_ext = cose.clone();
    with_ext.push(0xa0);
    assert!(super::attestation::parse_cose_p256_key(&with_ext, false).is_err());
    assert!(super::attestation::parse_cose_p256_key(&with_ext, true).is_ok());

    let mut wrong_alg = cose.clone();
    wrong_alg[4] = 0x27; // alg = -8 instead of -7
    assert!(super::attestation::parse_cose_p256_key(&wrong_alg, false).is_err());
    assert!(super::attestation::parse_cose_p256_key(&cose[..20], false).is_err());
    Ok(())
}

#[test]
fn rejects_expired_and_replayed_challenges() {
    assert!(ensure_challenge_live(9, None, 10).is_err());
    assert!(ensure_challenge_live(11, Some(10), 10).is_err());
    assert!(ensure_challenge_live(11, None, 10).is_ok());
}

#[test]
fn rejects_revoked_keys() {
    assert!(ensure_key_active(Some(10)).is_err());
    assert!(ensure_key_active(None).is_ok());
}

#[test]
fn accepts_only_sha256_plan_digests() {
    assert!(valid_digest(&"a".repeat(64)));
    assert!(!valid_digest(&"g".repeat(64)));
    assert!(!valid_digest(&"a".repeat(63)));
}

fn proof(flags: u8, count: u32, origin: &str, challenge: &[u8]) -> (Vec<u8>, Vec<u8>, Vec<u8>) {
    let encoded = URL_SAFE_NO_PAD.encode(challenge);
    let client = json!({"type":"webauthn.get","challenge":encoded,"origin":origin})
        .to_string()
        .into_bytes();
    let Ok(parsed) = Url::parse(origin) else {
        return (client, Vec::new(), challenge.to_vec());
    };
    let Some(host) = parsed.host_str() else {
        return (client, Vec::new(), challenge.to_vec());
    };
    let mut auth = Sha256::digest(host.as_bytes()).to_vec();
    auth.push(flags);
    auth.extend(count.to_be_bytes());
    (client, auth, challenge.to_vec())
}

fn signed_assertion(
    flags: u8,
    count: u32,
    origin: &str,
    challenge: &[u8],
    key: &SigningKey,
) -> (Vec<u8>, Vec<u8>, Vec<u8>) {
    let (client, auth, _) = proof(flags, count, origin, challenge);
    let mut signed = auth.clone();
    signed.extend(Sha256::digest(&client));
    let signature: p256::ecdsa::Signature = key.sign(&signed);
    (client, auth, signature.to_der().as_bytes().to_vec())
}

#[test]
fn accepts_valid_hardware_assertion() {
    let key = SigningKey::from_bytes((&[7u8; 32]).into());
    assert!(key.is_ok());
    let Ok(key) = key else { return };
    let (client, auth, sig) = signed_assertion(5, 1, "https://manager.example", b"challenge", &key);
    let origin = Url::parse("https://manager.example");
    assert!(origin.is_ok());
    let Ok(origin) = origin else { return };
    assert_eq!(
        verify_assertion(
            &origin,
            b"challenge",
            &client,
            &auth,
            &sig,
            key.verifying_key().to_sec1_point(false).as_bytes(),
            0
        )
        .ok(),
        Some(1)
    );
}

#[test]
fn rejects_missing_user_presence() {
    assert_rejected(
        4,
        1,
        "https://manager.example",
        b"challenge",
        b"challenge",
        0,
    );
}
#[test]
fn rejects_missing_user_verification() {
    assert_rejected(
        1,
        1,
        "https://manager.example",
        b"challenge",
        b"challenge",
        0,
    );
}
#[test]
fn rejects_wrong_rp_hash() {
    assert_rejected(5, 1, "https://other.example", b"challenge", b"challenge", 0);
}
#[test]
fn rejects_wrong_origin() {
    assert_rejected(5, 1, "https://evil.example", b"challenge", b"challenge", 0);
}
#[test]
fn rejects_tampered_plan_challenge() {
    assert_rejected(
        5,
        1,
        "https://manager.example",
        b"challenge",
        b"other-plan",
        0,
    );
}
#[test]
fn rejects_stale_challenge_value() {
    assert_rejected(
        5,
        1,
        "https://manager.example",
        b"challenge",
        b"expired-or-used",
        0,
    );
}
#[test]
fn rejects_non_increasing_sign_count() {
    assert_rejected(
        5,
        4,
        "https://manager.example",
        b"challenge",
        b"challenge",
        4,
    );
}

#[test]
fn accepts_zero_count_for_synced_passkey() {
    let key = SigningKey::from_bytes((&[7u8; 32]).into()).unwrap();
    let origin = Url::parse("https://manager.example").unwrap();
    let challenge = b"passkey challenge";
    let (client, auth, sig) = signed_assertion(
        0x1d,
        0,
        origin.as_str().trim_end_matches('/'),
        challenge,
        &key,
    );
    let public_key = key.verifying_key().to_sec1_point(false);
    assert_eq!(
        verify_assertion(
            &origin,
            challenge,
            &client,
            &auth,
            &sig,
            public_key.as_bytes(),
            0
        )
        .ok(),
        Some(0)
    );
    assert!(
        verify_assertion(
            &origin,
            challenge,
            &client,
            &auth,
            &sig,
            public_key.as_bytes(),
            1
        )
        .is_err()
    );
}
#[test]
fn rejects_invalid_signature() {
    let key = SigningKey::from_bytes((&[8u8; 32]).into());
    assert!(key.is_ok());
    let Ok(key) = key else { return };
    let (client, auth, _) = signed_assertion(5, 1, "https://manager.example", b"challenge", &key);
    let origin = Url::parse("https://manager.example");
    assert!(origin.is_ok());
    let Ok(origin) = origin else { return };
    assert_eq!(
        verify_assertion(
            &origin,
            b"challenge",
            &client,
            &auth,
            &[0; 64],
            key.verifying_key().to_sec1_point(false).as_bytes(),
            0
        )
        .err()
        .map(|e| matches!(e, ArmingError::Rejected)),
        Some(true)
    );
}

fn assert_rejected(
    flags: u8,
    count: u32,
    origin: &str,
    signed_challenge: &[u8],
    expected_challenge: &[u8],
    stored: i64,
) {
    let key = SigningKey::from_bytes((&[9u8; 32]).into());
    assert!(key.is_ok());
    let Ok(key) = key else { return };
    let (client, auth, sig) = signed_assertion(
        flags,
        count,
        "https://manager.example",
        signed_challenge,
        &key,
    );
    let parsed = Url::parse(origin);
    assert!(parsed.is_ok());
    let Ok(parsed) = parsed else { return };
    assert!(
        verify_assertion(
            &parsed,
            expected_challenge,
            &client,
            &auth,
            &sig,
            key.verifying_key().to_sec1_point(false).as_bytes(),
            stored
        )
        .is_err()
    );
}

#[test]
fn hardware_attestation_rejects_expired_root_and_non_cert_signing_ca() -> Result<(), &'static str> {
    let fixture = attestation_fixture()?;
    let leaf = build_test_cert(
        &fixture.root_key,
        &fixture.att_key,
        "CN=Test FIDO Root",
        "CN=Test YubiKey Leaf",
        false,
        fixture.before,
        fixture.after,
    )
    .ok_or("leaf")?;
    let x5c = vec![URL_SAFE_NO_PAD.encode(leaf.to_der().map_err(|_| "leaf_der")?)];
    let cred = fixture.cred_key.verifying_key().to_sec1_point(false);

    let expired_root = build_test_cert(
        &fixture.root_key,
        &fixture.root_key,
        "CN=Test FIDO Root",
        "CN=Test FIDO Root",
        true,
        SystemTime::now()
            .checked_sub(Duration::from_secs(7200))
            .ok_or("t0")?,
        SystemTime::now()
            .checked_sub(Duration::from_secs(60))
            .ok_or("t1")?,
    )
    .ok_or("expired")?;
    assert!(
        super::attestation::verify(
            &[expired_root],
            &x5c,
            &fixture.sig_b64,
            fixture.auth,
            fixture.client,
            cred.as_bytes()
        )
        .is_err()
    );

    let mut bad_ku_root = fixture.root.clone();
    let ku_der =
        x509_cert::ext::pkix::KeyUsage(x509_cert::ext::pkix::KeyUsages::DigitalSignature.into())
            .to_der()
            .map_err(|_| "ku")?;
    bad_ku_root
        .tbs_certificate
        .extensions
        .as_mut()
        .ok_or("exts")?
        .push(Extension {
            extn_id: ObjectIdentifier::new("2.5.29.15").map_err(|_| "oid")?,
            critical: true,
            extn_value: OctetString::new(ku_der).map_err(|_| "oct")?,
        });
    assert!(
        super::attestation::verify(
            &[bad_ku_root],
            &x5c,
            &fixture.sig_b64,
            fixture.auth,
            fixture.client,
            cred.as_bytes()
        )
        .is_err()
    );

    let mut malformed_ku_root = fixture.root.clone();
    malformed_ku_root
        .tbs_certificate
        .extensions
        .as_mut()
        .ok_or("exts")?
        .push(Extension {
            extn_id: ObjectIdentifier::new("2.5.29.15").map_err(|_| "oid")?,
            critical: true,
            extn_value: OctetString::new(vec![0xff, 0x00, 0x01]).map_err(|_| "oct")?,
        });
    assert!(
        super::attestation::verify(
            &[malformed_ku_root],
            &x5c,
            &fixture.sig_b64,
            fixture.auth,
            fixture.client,
            cred.as_bytes()
        )
        .is_err()
    );
    Ok(())
}

#[test]
fn hardware_attestation_enforces_path_len_constraint() -> Result<(), &'static str> {
    let fixture = attestation_fixture()?;
    let cred = fixture.cred_key.verifying_key().to_sec1_point(false);
    let inter_key = SigningKey::from_bytes((&[15u8; 32]).into()).map_err(|_| "inter_key")?;
    let mut restricted_root = fixture.root.clone();
    let bc0 = BasicConstraints {
        ca: true,
        path_len_constraint: Some(0),
    }
    .to_der()
    .map_err(|_| "bc0")?;
    restricted_root
        .tbs_certificate
        .extensions
        .as_mut()
        .ok_or("exts")?[0]
        .extn_value = OctetString::new(bc0).map_err(|_| "oct")?;
    let inter = build_test_cert(
        &fixture.root_key,
        &inter_key,
        "CN=Test FIDO Root",
        "CN=Test Intermediate",
        true,
        fixture.before,
        fixture.after,
    )
    .ok_or("inter")?;
    let leaf_i = build_test_cert(
        &inter_key,
        &fixture.att_key,
        "CN=Test Intermediate",
        "CN=Test YubiKey Leaf",
        false,
        fixture.before,
        fixture.after,
    )
    .ok_or("leaf_i")?;
    let deep_x5c = vec![
        URL_SAFE_NO_PAD.encode(leaf_i.to_der().map_err(|_| "li_der")?),
        URL_SAFE_NO_PAD.encode(inter.to_der().map_err(|_| "in_der")?),
    ];
    assert!(
        super::attestation::verify(
            std::slice::from_ref(&fixture.root),
            &deep_x5c,
            &fixture.sig_b64,
            fixture.auth,
            fixture.client,
            cred.as_bytes()
        )
        .is_ok()
    );
    assert!(
        super::attestation::verify(
            &[restricted_root],
            &deep_x5c,
            &fixture.sig_b64,
            fixture.auth,
            fixture.client,
            cred.as_bytes()
        )
        .is_err()
    );
    Ok(())
}

#[test]
fn scheduled_grant_expiry_caps_at_cutoff_and_rejects_far_or_stale_windows() {
    let now_s = 1_800_000_000;
    // Cutoff 2h away: expiry is the cutoff, not now + 24h and not now + 1h.
    assert_eq!(
        super::scheduled_grant_expiry(now_s, Some((now_s + 3600) * 1000), (now_s + 7200) * 1000)
            .ok(),
        Some(now_s + 7200)
    );
    // Cutoff exactly 24h away is allowed (advance signing bound).
    assert_eq!(
        super::scheduled_grant_expiry(now_s, Some(now_s * 1000), (now_s + 86_400) * 1000).ok(),
        Some(now_s + 86_400)
    );
    assert!(matches!(
        super::scheduled_grant_expiry(now_s, Some(now_s * 1000), (now_s + 86_400) * 1000 + 1,),
        Err(super::ScheduledWindowError::CutoffTooFar)
    ));
    // Stale cutoff and missing/inverted start are rejected.
    assert!(
        super::scheduled_grant_expiry(now_s, Some((now_s - 7200) * 1000), now_s * 1000).is_err()
    );
    assert!(super::scheduled_grant_expiry(now_s, None, (now_s + 3600) * 1000).is_err());
    assert!(
        super::scheduled_grant_expiry(now_s, Some((now_s + 3600) * 1000), (now_s + 3600) * 1000)
            .is_err()
    );
}

#[tokio::test]
async fn bound_grant_stops_counting_after_demotion_revocation_or_key_revoke() {
    let kind = crate::arming::DispatchJobKind::FirmwareRollout;
    let pool = sqlx::SqlitePool::connect("sqlite::memory:").await.unwrap();
    crate::bootstrap::storage::MIGRATIONS
        .run(&pool)
        .await
        .unwrap();
    let user_id: i64 = sqlx::query_scalar(
        "INSERT INTO users (username, password_hash, role) VALUES ('boss', '', 'admin') RETURNING id",
    )
    .fetch_one(&pool)
    .await
    .unwrap();
    let key_id: i64 = sqlx::query_scalar(
        "INSERT INTO hardware_keys (user_id, credential_id, public_key_sec1, label) \
         VALUES (?, ?, ?, 'k') RETURNING id",
    )
    .bind(user_id)
    .bind(vec![1u8; 16])
    .bind(vec![2u8; 65])
    .fetch_one(&pool)
    .await
    .unwrap();
    let digest = "ab".repeat(32);
    let grant_id: i64 = sqlx::query_scalar(
        "INSERT INTO armed_grants (plan_digest, window_key, key_id, user_id, sign_count, armed_at, expires_at, consumed_at) \
         VALUES (?, 'sched:w', ?, ?, 1, unixepoch(), unixepoch() + 3600, unixepoch()) RETURNING id",
    )
    .bind(&digest)
    .bind(key_id)
    .bind(user_id)
    .fetch_one(&pool)
    .await
    .unwrap();
    sqlx::query("INSERT INTO armed_grant_dispatch_bindings (grant_id, job_kind, job_id) VALUES (?, 'firmware_rollout', 7)")
        .bind(grant_id)
        .execute(&pool)
        .await
        .unwrap();
    let mut conn = pool.acquire().await.unwrap();
    assert!(
        super::rollout_grant_is_active(&mut conn, &digest, "sched:w", kind, 7)
            .await
            .unwrap()
    );
    // Demotion between stage and activate kills the bound grant.
    sqlx::query("UPDATE users SET role='viewer' WHERE id=?")
        .bind(user_id)
        .execute(&pool)
        .await
        .unwrap();
    assert!(
        !super::rollout_grant_is_active(&mut conn, &digest, "sched:w", kind, 7)
            .await
            .unwrap()
    );
    sqlx::query("UPDATE users SET role='admin' WHERE id=?")
        .bind(user_id)
        .execute(&pool)
        .await
        .unwrap();
    assert!(
        super::rollout_grant_is_active(&mut conn, &digest, "sched:w", kind, 7)
            .await
            .unwrap()
    );
    // Explicit revocation (demote/disable/Global Stop path) also kills it.
    sqlx::query("UPDATE armed_grants SET revoked_at=unixepoch() WHERE id=?")
        .bind(grant_id)
        .execute(&pool)
        .await
        .unwrap();
    assert!(
        !super::rollout_grant_is_active(&mut conn, &digest, "sched:w", kind, 7)
            .await
            .unwrap()
    );
    assert!(
        !super::grant_is_active_by_id(&mut conn, grant_id)
            .await
            .unwrap()
    );
}

#[tokio::test]
#[allow(clippy::too_many_lines)]
async fn verify_binds_held_scheduled_rollout_and_rejects_terminal_states() {
    use axum::{Extension, ServiceExt, body::Body, extract::Request, http::StatusCode};
    use std::convert::Infallible;

    async fn send(
        mut app: impl ServiceExt<Request, Response = axum::response::Response, Error = Infallible>,
        request: Request,
    ) -> axum::response::Response {
        app.call(request).await.unwrap()
    }
    async fn fixture(
        status: &str,
    ) -> (
        axum::Router,
        sqlx::SqlitePool,
        i64,
        SigningKey,
        Vec<u8>,
        i64,
    ) {
        let pool = sqlx::sqlite::SqlitePoolOptions::new()
            .max_connections(1)
            .connect("sqlite::memory:")
            .await
            .unwrap();
        crate::bootstrap::storage::MIGRATIONS
            .run(&pool)
            .await
            .unwrap();
        let user_id: i64 = sqlx::query_scalar(
            "INSERT INTO users (username, password_hash, role) VALUES ('test-admin', '', 'admin') RETURNING id",
        )
        .fetch_one(&pool)
        .await
        .unwrap();
        let key = SigningKey::from_bytes((&[7u8; 32]).into()).unwrap();
        let cred = vec![9u8; 16];
        let _key_id: i64 = sqlx::query_scalar(
            "INSERT INTO hardware_keys (user_id, credential_id, public_key_sec1, label) VALUES (?,?,?,'k') RETURNING id",
        )
        .bind(user_id)
        .bind(&cred)
        .bind(key.verifying_key().to_sec1_point(false).as_bytes())
        .fetch_one(&pool)
        .await
        .unwrap();
        let now_s: i64 = sqlx::query_scalar("SELECT unixepoch()")
            .fetch_one(&pool)
            .await
            .unwrap();
        let challenge = vec![42u8; 32];
        let challenge_id: i64 = sqlx::query_scalar(
            "INSERT INTO arming_challenges (challenge,user_id,purpose,plan_digest,window_key,expires_at) VALUES (?,?,'arm',?,'sched:w',unixepoch()+120) RETURNING id",
        )
        .bind(&challenge)
        .bind(user_id)
        .bind("ab".repeat(32))
        .fetch_one(&pool)
        .await
        .unwrap();
        sqlx::query(
            "INSERT INTO firmware_rollouts (status,window_key,cutoff_utc_ms,ramp_ordinal,job_id,plan_digest,scheduled,start_utc_ms) VALUES (?, 'sched:w', ?, 1, 'fw-1', ?, 1, ?)",
        )
        .bind(status)
        .bind((now_s + 7200) * 1000)
        .bind("ab".repeat(32))
        .bind((now_s + 3600) * 1000)
        .execute(&pool)
        .await
        .unwrap();
        let origin = Url::parse("https://manager.example").unwrap();
        let app = super::web::admin_router(
            pool.clone(),
            &origin,
            Vec::new(),
            false,
            AuditSinkStatus::Disabled,
        )
        .layer(Extension(crate::auth::Admin::for_test()));
        (app, pool, challenge_id, key, cred, now_s)
    }
    async fn verify(
        app: axum::Router,
        challenge_id: i64,
        key: &SigningKey,
        cred: &[u8],
    ) -> axum::http::StatusCode {
        let (client, auth, sig) =
            signed_assertion(5, 1, "https://manager.example", &[42u8; 32], key);
        let body = json!({
            "challenge_id": challenge_id,
            "credential_id": URL_SAFE_NO_PAD.encode(cred),
            "client_data_json": URL_SAFE_NO_PAD.encode(&client),
            "authenticator_data": URL_SAFE_NO_PAD.encode(&auth),
            "signature": URL_SAFE_NO_PAD.encode(&sig),
        });
        let request = Request::post("/api/arming/verify")
            .header("content-type", "application/json")
            .body(Body::from(body.to_string()))
            .unwrap();
        let response = send(app, request).await;
        response.status()
    }
    // Held scheduled rollout: expiry is the cutoff, never now + 1h manual.
    let (app, pool, cid, key, cred, now_s) = fixture("held").await;
    assert_eq!(verify(app, cid, &key, &cred).await, StatusCode::OK);
    let expires_at: i64 = sqlx::query_scalar("SELECT expires_at FROM armed_grants")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(expires_at, now_s + 7200);
    assert!(expires_at > now_s + 3600);
    for status in ["cancelled", "complete"] {
        let (app, pool, cid, key, cred, _) = fixture(status).await;
        assert_ne!(
            verify(app, cid, &key, &cred).await,
            StatusCode::OK,
            "{status}"
        );
        let grants: i64 = sqlx::query_scalar("SELECT count(*) FROM armed_grants")
            .fetch_one(&pool)
            .await
            .unwrap();
        assert_eq!(grants, 0, "{status}");
    }
}

#[tokio::test]
async fn revoking_key_marks_consumed_bound_grants_revoked() {
    use axum::Extension;

    let pool = sqlx::sqlite::SqlitePoolOptions::new()
        .max_connections(1)
        .connect("sqlite::memory:")
        .await
        .unwrap();
    crate::bootstrap::storage::MIGRATIONS
        .run(&pool)
        .await
        .unwrap();
    let user_id: i64 = sqlx::query_scalar(
        "INSERT INTO users (username, password_hash, role) VALUES ('test-admin', '', 'admin') RETURNING id",
    )
    .fetch_one(&pool)
    .await
    .unwrap();
    let key = SigningKey::from_bytes((&[21u8; 32]).into()).unwrap();
    let key_id = insert_test_key(&pool, user_id, b"target", &key).await;
    insert_test_key(&pool, user_id, b"authorizer", &key).await;
    let grant_id: i64 = sqlx::query_scalar(
        "INSERT INTO armed_grants (plan_digest, window_key, key_id, user_id, sign_count, armed_at, expires_at, consumed_at) VALUES (?, 'sched:w', ?, ?, 1, unixepoch(), unixepoch()+3600, unixepoch()) RETURNING id",
    )
    .bind("ab".repeat(32))
    .bind(key_id)
    .bind(user_id)
    .fetch_one(&pool)
    .await
    .unwrap();
    sqlx::query("INSERT INTO armed_grant_dispatch_bindings (grant_id, job_kind, job_id) VALUES (?, 'firmware_rollout', 7)")
        .bind(grant_id)
        .execute(&pool)
        .await
        .unwrap();
    let origin = Url::parse("https://manager.example").unwrap();
    let app = super::web::admin_router(
        pool.clone(),
        &origin,
        Vec::new(),
        false,
        AuditSinkStatus::Disabled,
    )
    .layer(Extension(crate::auth::Admin::for_test()));
    let path = format!("/api/arming/keys/{key_id}");
    let missing = arming_request(app.clone(), "DELETE", &path, None).await;
    assert_eq!(missing.status(), axum::http::StatusCode::FORBIDDEN);
    let challenge =
        key_operation_challenge(&app, json!({"operation":"revoke","key_id":key_id})).await;
    let proof = assertion_body(&challenge, b"authorizer", &key, 1);
    let wrong_target = format!("/api/arming/keys/{}", key_id + 1);
    let wrong = arming_request(app.clone(), "DELETE", &wrong_target, Some(&proof)).await;
    assert_eq!(wrong.status(), axum::http::StatusCode::FORBIDDEN);
    let response = arming_request(app.clone(), "DELETE", &path, Some(&proof)).await;
    assert_eq!(response.status(), axum::http::StatusCode::OK);
    let last = arming_request(app.clone(), "DELETE", &wrong_target, None).await;
    assert_eq!(last.status(), axum::http::StatusCode::CONFLICT);
    assert!(
        response_json(last).await["detail"]
            .as_str()
            .unwrap()
            .contains("last active arming key")
    );
    let revoked_at: Option<i64> =
        sqlx::query_scalar("SELECT revoked_at FROM armed_grants WHERE id=?")
            .bind(grant_id)
            .fetch_one(&pool)
            .await
            .unwrap();
    assert!(revoked_at.is_some());
}

#[tokio::test]
async fn verify_is_rejected_while_global_stop_is_engaged() {
    use axum::{Extension, ServiceExt, body::Body, extract::Request, http::StatusCode};
    use std::convert::Infallible;

    async fn send(
        mut app: impl ServiceExt<Request, Response = axum::response::Response, Error = Infallible>,
        request: Request,
    ) -> axum::response::Response {
        app.call(request).await.unwrap()
    }
    let pool = sqlx::sqlite::SqlitePoolOptions::new()
        .max_connections(1)
        .connect("sqlite::memory:")
        .await
        .unwrap();
    crate::bootstrap::storage::MIGRATIONS
        .run(&pool)
        .await
        .unwrap();
    let user_id: i64 = sqlx::query_scalar(
        "INSERT INTO users (username, password_hash, role) VALUES ('test-admin', '', 'admin') RETURNING id",
    )
    .fetch_one(&pool)
    .await
    .unwrap();
    let key = SigningKey::from_bytes((&[7u8; 32]).into()).unwrap();
    let cred = vec![9u8; 16];
    sqlx::query(
        "INSERT INTO hardware_keys (user_id, credential_id, public_key_sec1, label) VALUES (?,?,?,'k')",
    )
    .bind(user_id)
    .bind(&cred)
    .bind(key.verifying_key().to_sec1_point(false).as_bytes())
    .execute(&pool)
    .await
    .unwrap();
    let challenge_id: i64 = sqlx::query_scalar(
        "INSERT INTO arming_challenges (challenge,user_id,purpose,plan_digest,window_key,expires_at) VALUES (?,?,'arm',?,'manual:w',unixepoch()+120) RETURNING id",
    )
    .bind(vec![42u8; 32])
    .bind(user_id)
    .bind("ab".repeat(32))
    .fetch_one(&pool)
    .await
    .unwrap();
    sqlx::query(
        "UPDATE config_stop SET actor='test-admin', reason='halt', stopped_at=unixepoch() WHERE singleton=1",
    )
    .execute(&pool)
    .await
    .unwrap();
    let origin = Url::parse("https://manager.example").unwrap();
    let app = super::web::admin_router(
        pool.clone(),
        &origin,
        Vec::new(),
        false,
        AuditSinkStatus::Disabled,
    )
    .layer(Extension(crate::auth::Admin::for_test()));
    let (client, auth, sig) = signed_assertion(5, 1, "https://manager.example", &[42u8; 32], &key);
    let make_request = |app: axum::Router| {
        let body = json!({
            "challenge_id": challenge_id,
            "credential_id": URL_SAFE_NO_PAD.encode(&cred),
            "client_data_json": URL_SAFE_NO_PAD.encode(&client),
            "authenticator_data": URL_SAFE_NO_PAD.encode(&auth),
            "signature": URL_SAFE_NO_PAD.encode(&sig),
        });
        let request = Request::post("/api/arming/verify")
            .header("content-type", "application/json")
            .body(Body::from(body.to_string()))
            .unwrap();
        send(app, request)
    };
    let response = make_request(app.clone()).await;
    assert_ne!(response.status(), StatusCode::OK);
    let grants: i64 = sqlx::query_scalar("SELECT count(*) FROM armed_grants")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(grants, 0);
    // The challenge was not consumed: after Clear Stop the same
    // assertion arms successfully.
    sqlx::query(
        "UPDATE config_stop SET actor=NULL, reason=NULL, stopped_at=NULL WHERE singleton=1",
    )
    .execute(&pool)
    .await
    .unwrap();
    let response = make_request(app).await;
    assert_eq!(response.status(), StatusCode::OK);
}

async fn arming_request(
    mut app: impl axum::ServiceExt<
        axum::extract::Request,
        Response = axum::response::Response,
        Error = std::convert::Infallible,
    >,
    method: &str,
    path: &str,
    body: Option<&serde_json::Value>,
) -> axum::response::Response {
    use axum::{body::Body, extract::Request};
    let request = Request::builder().method(method).uri(path);
    let request = match body {
        Some(value) => request
            .header("content-type", "application/json")
            .body(Body::from(value.to_string())),
        None => request.body(Body::empty()),
    };
    app.call(request.unwrap()).await.unwrap()
}

async fn response_json(response: axum::response::Response) -> serde_json::Value {
    let bytes = axum::body::to_bytes(response.into_body(), 16 * 1024)
        .await
        .unwrap();
    serde_json::from_slice(&bytes).unwrap()
}

async fn key_operation_challenge(
    app: &axum::Router,
    operation: serde_json::Value,
) -> serde_json::Value {
    let response = arming_request(
        app.clone(),
        "POST",
        "/api/arming/keys/assertion-challenge",
        Some(&operation),
    )
    .await;
    assert_eq!(response.status(), axum::http::StatusCode::OK);
    response_json(response).await
}

fn assertion_body(
    challenge: &serde_json::Value,
    credential: &[u8],
    key: &SigningKey,
    count: u32,
) -> serde_json::Value {
    let bytes = URL_SAFE_NO_PAD
        .decode(challenge["challenge"].as_str().unwrap())
        .unwrap();
    let (client, auth, signature) =
        signed_assertion(5, count, "https://manager.example", &bytes, key);
    json!({
        "challenge_id": challenge["id"],
        "credential_id": URL_SAFE_NO_PAD.encode(credential),
        "client_data_json": URL_SAFE_NO_PAD.encode(client),
        "authenticator_data": URL_SAFE_NO_PAD.encode(auth),
        "signature": URL_SAFE_NO_PAD.encode(signature)
    })
}

async fn arming_test_pool() -> sqlx::SqlitePool {
    let pool = sqlx::sqlite::SqlitePoolOptions::new()
        .max_connections(1)
        .connect("sqlite::memory:")
        .await
        .unwrap();
    crate::bootstrap::storage::MIGRATIONS
        .run(&pool)
        .await
        .unwrap();
    sqlx::query(
        "INSERT INTO users (id, username, password_hash, role) VALUES
         (1, 'first-admin', '', 'admin'), (2, 'test-admin', '', 'admin')",
    )
    .execute(&pool)
    .await
    .unwrap();
    pool
}

async fn insert_test_key(
    pool: &sqlx::SqlitePool,
    user_id: i64,
    credential: &[u8],
    key: &SigningKey,
) -> i64 {
    sqlx::query_scalar(
        "INSERT INTO hardware_keys (user_id, credential_id, public_key_sec1, label)
         VALUES (?,?,?,'test key') RETURNING id",
    )
    .bind(user_id)
    .bind(credential)
    .bind(key.verifying_key().to_sec1_point(false).as_bytes())
    .fetch_one(pool)
    .await
    .unwrap()
}

async fn registration_body(
    app: &axum::Router,
    fixture: &AttestationFixture,
    certificate: &Certificate,
    credential: u8,
    key: &SigningKey,
) -> serde_json::Value {
    let challenge = response_json(
        arming_request(app.clone(), "POST", "/api/arming/keys/challenge", None).await,
    )
    .await;
    let client = json!({
        "type":"webauthn.create", "challenge":challenge["challenge"], "origin":"https://manager.example"
    }).to_string();
    let sec1 = key.verifying_key().to_sec1_point(false);
    let bytes = sec1.as_bytes();
    let mut auth = Sha256::digest(b"manager.example").to_vec();
    auth.push(0x45);
    auth.extend(0_u32.to_be_bytes());
    auth.extend([0_u8; 16]);
    auth.extend(1_u16.to_be_bytes());
    auth.push(credential);
    auth.extend([0xa5, 0x01, 0x02, 0x03, 0x26, 0x20, 0x01, 0x21, 0x58, 0x20]);
    auth.extend_from_slice(&bytes[1..33]);
    auth.extend([0x22, 0x58, 0x20]);
    auth.extend_from_slice(&bytes[33..65]);
    let mut signed = auth.clone();
    signed.extend(Sha256::digest(client.as_bytes()));
    let signature: p256::ecdsa::Signature = fixture.att_key.sign(&signed);
    json!({
        "challenge_id": challenge["id"],
        "credential_id": URL_SAFE_NO_PAD.encode([credential]),
        "public_key_sec1": URL_SAFE_NO_PAD.encode(bytes),
        "client_data_json": URL_SAFE_NO_PAD.encode(client),
        "authenticator_data": URL_SAFE_NO_PAD.encode(auth),
        "attestation_x5c": [URL_SAFE_NO_PAD.encode(certificate.to_der().unwrap())],
        "attestation_signature": URL_SAFE_NO_PAD.encode(signature.to_der().as_bytes()),
        "attestation_format":"packed",
        "label":"test key"
    })
}

#[tokio::test]
async fn enrollment_bootstraps_then_requires_fresh_enrollment_proof() {
    use axum::{Extension, http::StatusCode};
    let pool = arming_test_pool().await;
    let fx = attestation_fixture().unwrap();
    let cert = build_test_cert(
        &fx.root_key,
        &fx.att_key,
        "CN=Test FIDO Root",
        "CN=Test FIDO Leaf",
        false,
        fx.before,
        fx.after,
    )
    .unwrap();
    let origin = Url::parse("https://manager.example").unwrap();
    let app = super::admin_router(
        pool.clone(),
        &origin,
        vec![fx.root.clone()],
        false,
        AuditSinkStatus::Disabled,
    )
    .layer(Extension(crate::auth::Admin::for_test()));
    let first_key = &fx.cred_key;
    let path = "/api/arming/keys";
    let first = registration_body(&app, &fx, &cert, 1, first_key).await;
    assert_eq!(
        arming_request(app.clone(), "POST", path, Some(&first))
            .await
            .status(),
        StatusCode::OK
    );

    let second_key = SigningKey::from_bytes((&[23_u8; 32]).into()).unwrap();
    let mut second = registration_body(&app, &fx, &cert, 2, &second_key).await;
    assert_eq!(
        arming_request(app.clone(), "POST", path, Some(&second))
            .await
            .status(),
        StatusCode::FORBIDDEN
    );
    let wrong_purpose =
        key_operation_challenge(&app, json!({"operation":"revoke","key_id":1})).await;
    second["assertion"] = assertion_body(&wrong_purpose, &[1], first_key, 1);
    assert_eq!(
        arming_request(app.clone(), "POST", path, Some(&second))
            .await
            .status(),
        StatusCode::FORBIDDEN
    );

    let challenge = key_operation_challenge(&app, json!({"operation":"enroll"})).await;
    let assertion = assertion_body(&challenge, &[1], first_key, 0);
    second["assertion"] = assertion.clone();
    assert_eq!(
        arming_request(app.clone(), "POST", path, Some(&second))
            .await
            .status(),
        StatusCode::OK
    );
    let mut third = registration_body(&app, &fx, &cert, 3, &second_key).await;
    third["assertion"] = assertion;
    assert_eq!(
        arming_request(app.clone(), "POST", path, Some(&third))
            .await
            .status(),
        StatusCode::FORBIDDEN
    );

    let challenge = key_operation_challenge(&app, json!({"operation":"enroll"})).await;
    third["assertion"] = assertion_body(&challenge, &[1], first_key, 1);
    sqlx::query("UPDATE hardware_keys SET revoked_at=unixepoch() WHERE credential_id=x'01'")
        .execute(&pool)
        .await
        .unwrap();
    assert_eq!(
        arming_request(app.clone(), "POST", path, Some(&third))
            .await
            .status(),
        StatusCode::FORBIDDEN
    );

    let expired = key_operation_challenge(&app, json!({"operation":"enroll"})).await;
    sqlx::query("UPDATE arming_challenges SET expires_at=unixepoch() WHERE id=?")
        .bind(expired["id"].as_i64().unwrap())
        .execute(&pool)
        .await
        .unwrap();
    third["assertion"] = assertion_body(&expired, &[2], &second_key, 1);
    assert_eq!(
        arming_request(app.clone(), "POST", path, Some(&third))
            .await
            .status(),
        StatusCode::FORBIDDEN
    );
}

#[tokio::test]
async fn second_admin_stages_and_verifies_only_with_their_own_key() {
    use axum::{Extension, http::StatusCode};
    let pool = arming_test_pool().await;
    let key = SigningKey::from_bytes((&[31_u8; 32]).into()).unwrap();
    insert_test_key(&pool, 1, b"other", &key).await;
    insert_test_key(&pool, 2, b"own", &key).await;
    let revoked = insert_test_key(&pool, 2, b"revoked", &key).await;
    sqlx::query("UPDATE hardware_keys SET revoked_at=unixepoch() WHERE id=?")
        .bind(revoked)
        .execute(&pool)
        .await
        .unwrap();

    let origin = Url::parse("https://manager.example").unwrap();
    let app = super::admin_router(
        pool.clone(),
        &origin,
        vec![],
        false,
        AuditSinkStatus::Disabled,
    )
    .layer(Extension(crate::auth::Admin::for_test()))
    .merge(
        super::operator_router(pool.clone(), false)
            .layer(Extension(crate::auth::InventoryActor::admin_for_test())),
    );
    let stage = json!({"plan_digest":"ab".repeat(32), "window_key":"sched:w"});
    let path = "/api/arming/challenges";
    let staged = arming_request(app.clone(), "POST", path, Some(&stage)).await;
    assert_eq!(staged.status(), StatusCode::OK);
    let challenge = response_json(staged).await;
    assert_eq!(
        challenge["allow_credentials"],
        json!([URL_SAFE_NO_PAD.encode(b"own")])
    );
    let verify = "/api/arming/verify";
    let wrong_key = assertion_body(&challenge, b"other", &key, 1);
    assert_eq!(
        arming_request(app.clone(), "POST", verify, Some(&wrong_key))
            .await
            .status(),
        StatusCode::BAD_REQUEST
    );
    let own_key = assertion_body(&challenge, b"own", &key, 1);
    assert_eq!(
        arming_request(app.clone(), "POST", verify, Some(&own_key))
            .await
            .status(),
        StatusCode::OK
    );

    sqlx::query(
        "INSERT INTO firmware_rollouts (status,window_key,cutoff_utc_ms,ramp_ordinal,job_id,plan_digest,scheduled,start_utc_ms)
         VALUES ('held','sched:w',(unixepoch()+90000)*1000,1,'fw-1',?,1,(unixepoch()+88000)*1000)",
    )
    .bind("ab".repeat(32)).execute(&pool).await.unwrap();
    let staged = arming_request(app.clone(), "POST", path, Some(&stage)).await;
    let challenge = response_json(staged).await;
    let own_key = assertion_body(&challenge, b"own", &key, 2);
    let denied = arming_request(app.clone(), "POST", verify, Some(&own_key)).await;
    assert_eq!(denied.status(), StatusCode::BAD_REQUEST);
    assert_eq!(
        response_json(denied).await["detail"],
        "The scheduled cutoff must be within 24 hours. Arm closer to the cutoff."
    );
}

#[tokio::test]
#[expect(
    clippy::too_many_lines,
    reason = "Exercise the full credential and grant lifecycle"
)]
async fn bench_key_requires_opt_in_and_uses_single_use_scheduled_grant() {
    use axum::{Extension, http::StatusCode};

    let pool = arming_test_pool().await;
    let origin = Url::parse("https://manager.example").unwrap();
    let app = |username: &str, enabled| {
        super::admin_router(
            pool.clone(),
            &origin,
            vec![],
            enabled,
            AuditSinkStatus::Disabled,
        )
        .layer(Extension(crate::auth::Admin::named_for_test(username)))
        .merge(
            super::operator_router(pool.clone(), enabled).layer(Extension(
                crate::auth::InventoryActor::named_admin_for_test(username),
            )),
        )
    };
    let fixture = attestation_fixture().unwrap();
    let mut registration = registration_body(
        &app("test-admin", true),
        &fixture,
        &fixture.root,
        29,
        &fixture.cred_key,
    )
    .await;
    registration["attestation_format"] = json!("none");
    let fields = registration.as_object_mut().unwrap();
    fields.remove("attestation_x5c");
    fields.remove("attestation_signature");
    let path = "/api/arming/keys";
    assert_eq!(
        arming_request(app("test-admin", false), "POST", path, Some(&registration))
            .await
            .status(),
        StatusCode::BAD_REQUEST
    );
    registration["dev_bench_key"] = json!(true);
    assert_eq!(
        arming_request(app("test-admin", true), "POST", path, Some(&registration))
            .await
            .status(),
        StatusCode::BAD_REQUEST
    );
    sqlx::query("UPDATE users SET username='dev-bench' WHERE id=2")
        .execute(&pool)
        .await
        .unwrap();
    let off = app("dev-bench", false);
    let on = app("dev-bench", true);
    assert_eq!(
        arming_request(off.clone(), "POST", path, Some(&registration))
            .await
            .status(),
        StatusCode::BAD_REQUEST
    );
    assert_eq!(
        arming_request(on.clone(), "POST", path, Some(&registration))
            .await
            .status(),
        StatusCode::OK
    );
    let digest = "ab".repeat(32);
    sqlx::query(
        "INSERT INTO firmware_rollouts (status,window_key,cutoff_utc_ms,ramp_ordinal,job_id,plan_digest,scheduled,start_utc_ms)
         VALUES ('queued','sched:bench',(unixepoch()+1800)*1000,1,'fw-1',?,1,unixepoch()*1000)",
    ).bind(&digest).execute(&pool).await.unwrap();
    let plan = json!({"plan_digest": digest, "window_key":"sched:bench"});
    let staged = "/api/arming/challenges";
    let verify = "/api/arming/verify";
    let consume = "/api/arming/grants/consume";
    let off_challenge =
        response_json(arming_request(off.clone(), "POST", staged, Some(&plan)).await).await;
    assert_eq!(off_challenge["allow_credentials"], json!([]));
    let assertion = assertion_body(&off_challenge, &[29], &fixture.cred_key, 0);
    assert_eq!(
        arming_request(off, "POST", verify, Some(&assertion))
            .await
            .status(),
        StatusCode::BAD_REQUEST
    );

    let challenge =
        response_json(arming_request(on.clone(), "POST", staged, Some(&plan)).await).await;
    assert_eq!(challenge["require_hardware_key"], true);
    assert_eq!(
        challenge["allow_credentials"],
        json!([URL_SAFE_NO_PAD.encode([29])])
    );
    let bad_signature = assertion_body(&challenge, &[29], &fixture.att_key, 0);
    assert_eq!(
        arming_request(on.clone(), "POST", verify, Some(&bad_signature))
            .await
            .status(),
        StatusCode::BAD_REQUEST
    );
    let assertion = assertion_body(&challenge, &[29], &fixture.cred_key, 0);
    assert_eq!(
        arming_request(on.clone(), "POST", verify, Some(&assertion))
            .await
            .status(),
        StatusCode::OK
    );
    assert_eq!(
        arming_request(on.clone(), "POST", verify, Some(&assertion))
            .await
            .status(),
        StatusCode::BAD_REQUEST
    );
    let wrong_window = json!({"plan_digest": digest, "window_key":"sched:other"});
    let wrong_digest = json!({"plan_digest": "cd".repeat(32), "window_key":"sched:bench"});
    for wrong in [&wrong_window, &wrong_digest] {
        assert_eq!(
            arming_request(on.clone(), "POST", consume, Some(wrong))
                .await
                .status(),
            StatusCode::BAD_REQUEST
        );
    }
    assert_eq!(
        arming_request(on.clone(), "POST", consume, Some(&plan))
            .await
            .status(),
        StatusCode::OK
    );
    assert_eq!(
        arming_request(on.clone(), "POST", consume, Some(&plan))
            .await
            .status(),
        StatusCode::BAD_REQUEST
    );
    let events: Vec<String> = sqlx::query_scalar(
        "SELECT action FROM audit_events WHERE json_type(detail_json,'$.dev_bench_key')='true' ORDER BY id",
    ).fetch_all(&pool).await.unwrap();
    assert_eq!(
        events,
        [
            "arming.key_registered",
            "arming.grant.issued",
            "arming.grant_armed",
            "arming.grant_consumed",
        ]
    );
    let challenge =
        response_json(arming_request(on.clone(), "POST", staged, Some(&plan)).await).await;
    let assertion = assertion_body(&challenge, &[29], &fixture.cred_key, 0);
    assert_eq!(
        arming_request(on.clone(), "POST", verify, Some(&assertion))
            .await
            .status(),
        StatusCode::OK
    );
    super::enforce_hardware_key_policy(&pool).await.unwrap();
    assert_eq!(
        arming_request(on, "POST", consume, Some(&plan))
            .await
            .status(),
        StatusCode::BAD_REQUEST
    );
}
