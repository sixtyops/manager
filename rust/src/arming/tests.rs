use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
use p256::ecdsa::{SigningKey, signature::Signer};
use serde_json::json;
use sha2::{Digest, Sha256};
use url::Url;

use super::{
    ArmingError, ensure_challenge_live, ensure_key_active, valid_digest, verify_assertion,
};

#[test]
fn hardware_attestation_fails_closed_without_trusted_roots() {
    assert!(
        super::attestation::verify(&[], &[String::from("not-a-certificate")], "", &[], &[], &[])
            .is_err()
    );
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
