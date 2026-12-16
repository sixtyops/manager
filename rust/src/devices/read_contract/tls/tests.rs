use std::net::SocketAddr;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use base64::Engine as _;
use rustls::client::danger::ServerCertVerifier as _;
use rustls::pki_types::{CertificateDer, PrivateKeyDer, ServerName, UnixTime};
use sha2::{Digest, Sha256};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;
use x509_cert::der::Decode as _;

use super::{PinVerifier, Refusal, capture, client, config};
use crate::read_contract::Fingerprint;

const CA_TRUE_CERT: &str = include_str!("testdata/ca_true_cert.pem");
const CA_TRUE_KEY: &str = include_str!("testdata/ca_true_key.pem");
const EXPIRED_CERT: &str = include_str!("testdata/expired_cert.pem");
const WEAK_CERT: &str = include_str!("testdata/weak_cert.pem");
const EE_CERT: &str = include_str!("testdata/ee_cert.pem");
const EE_KEY: &str = include_str!("testdata/ee_key.pem");
const KU_CERTSIGN_ONLY_CERT: &str = include_str!("testdata/ku_certsign_only_cert.pem");
const UNKNOWN_CRITICAL_CERT: &str = include_str!("testdata/unknown_critical_cert.pem");
const LEGACY_V1_CERT: &str = include_str!("testdata/legacy_v1_rsa1024_cert.pem");
const LEGACY_V1_SIG: &str = include_str!("testdata/legacy_v1_rsa1024_sig.b64");
const NOT_YET_VALID_CERT: &str = include_str!("testdata/not_yet_valid_cert.pem");

fn pem_der(pem: &str) -> Vec<u8> {
    let body: String = pem
        .lines()
        .filter(|line| !line.starts_with("-----"))
        .collect();
    base64::engine::general_purpose::STANDARD
        .decode(body)
        .unwrap()
}

fn cert_der(pem: &str) -> CertificateDer<'static> {
    CertificateDer::from(pem_der(pem))
}

fn fingerprint(pem: &str) -> Fingerprint {
    Sha256::digest(pem_der(pem)).into()
}

fn verifier(pin: Option<Fingerprint>) -> Arc<PinVerifier> {
    config(pin).unwrap().1
}

fn server_name() -> ServerName<'static> {
    ServerName::try_from("127.0.0.1").unwrap()
}

fn verify(
    verifier: &PinVerifier,
    leaf: &CertificateDer<'_>,
    chain: &[CertificateDer<'_>],
) -> Result<(), rustls::Error> {
    verifier
        .verify_server_cert(leaf, chain, &server_name(), &[], UnixTime::now())
        .map(|_| ())
}

/// Start a loopback TLS server. Records the request byte count of the
/// first accepted connection so tests can prove capture sends no HTTP.
/// The server accepts exactly `connections` connections, then stops.
async fn serve(
    cert_pem: &str,
    key_pem: &str,
    tls12_only: bool,
    connections: usize,
) -> (
    SocketAddr,
    Arc<Mutex<Vec<usize>>>,
    tokio::task::JoinHandle<()>,
) {
    let certs = vec![cert_der(cert_pem)];
    let key = PrivateKeyDer::try_from(pem_der(key_pem)).unwrap();
    let mut config = if tls12_only {
        rustls::ServerConfig::builder_with_protocol_versions(&[&rustls::version::TLS12])
    } else {
        rustls::ServerConfig::builder_with_protocol_versions(&[
            &rustls::version::TLS13,
            &rustls::version::TLS12,
        ])
    }
    .with_no_client_auth()
    .with_single_cert(certs, key)
    .unwrap();
    config.alpn_protocols = vec![b"http/1.1".to_vec()];
    let acceptor = tokio_rustls::TlsAcceptor::from(Arc::new(config));
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let seen = Arc::new(Mutex::new(Vec::new()));
    let recorded = Arc::clone(&seen);
    let handle = tokio::spawn(async move {
        for _ in 0..connections {
            let Ok((stream, _)) = listener.accept().await else {
                recorded.lock().unwrap().push(usize::MAX);
                continue;
            };
            match acceptor.accept(stream).await {
                Ok(mut tls) => {
                    let mut buf = [0_u8; 1024];
                    let read = tokio::time::timeout(Duration::from_secs(5), tls.read(&mut buf))
                        .await
                        .ok()
                        .and_then(Result::ok)
                        .unwrap_or(0);
                    recorded.lock().unwrap().push(read);
                    if read > 0 {
                        let _ = tls
                            .write_all(
                                b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\nok",
                            )
                            .await;
                    }
                }
                Err(_) => recorded.lock().unwrap().push(0),
            }
        }
    });
    (addr, seen, handle)
}

async fn finish(handle: tokio::task::JoinHandle<()>) {
    tokio::time::timeout(Duration::from_secs(10), handle)
        .await
        .unwrap()
        .unwrap();
}

#[tokio::test]
async fn ca_true_capture_pinned_tls12_and_wrong_pin() {
    let (addr, seen, server) = serve(CA_TRUE_CERT, CA_TRUE_KEY, true, 3).await;
    let deadline = tokio::time::Instant::now() + Duration::from_secs(10);

    // Unpinned capture returns the exact leaf fingerprint and stops
    // before any HTTP request leaves the client.
    let pin = capture(addr, deadline).await.unwrap();
    assert_eq!(pin, fingerprint(CA_TRUE_CERT));

    // Pinned client completes a real TLS 1.2 handshake and request.
    let (https, _) = client(Some(pin)).unwrap();
    let response = https
        .get(format!("https://127.0.0.1:{}/", addr.port()))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 200);
    assert_eq!(response.text().await.unwrap(), "ok");

    // Wrong pin never connects and reports the certificate changed.
    let (wrong, wrong_verifier) = client(Some([0xAA; 32])).unwrap();
    assert!(
        wrong
            .get(format!("https://127.0.0.1:{}/", addr.port()))
            .send()
            .await
            .is_err()
    );
    assert!(matches!(
        wrong_verifier.refusal.get(),
        Some(Refusal::Changed)
    ));

    finish(server).await;
    let seen = seen.lock().unwrap();
    assert_eq!(seen.first(), Some(&0), "capture must not send HTTP");
    assert!(seen[1] > 0, "pinned request must reach the server");
}

#[tokio::test]
async fn ca_false_end_entity_still_captures_and_connects() {
    let (addr, _seen, server) = serve(EE_CERT, EE_KEY, false, 2).await;
    let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
    let pin = capture(addr, deadline).await.unwrap();
    assert_eq!(pin, fingerprint(EE_CERT));

    let (https, _) = client(Some(pin)).unwrap();
    let response = https
        .get(format!("https://127.0.0.1:{}/", addr.port()))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 200);

    finish(server).await;
}

#[test]
fn expired_ca_true_is_rejected() {
    let leaf = cert_der(EXPIRED_CERT);
    let pinned = verifier(Some(fingerprint(EXPIRED_CERT)));
    assert!(verify(&pinned, &leaf, &[]).is_err());
    assert!(matches!(pinned.refusal.get(), Some(Refusal::InvalidTls)));
    assert!(!pinned.self_signed_ca_leaf_ok(&leaf, UnixTime::now()));
}

#[test]
fn chained_ca_true_is_rejected() {
    let leaf = cert_der(CA_TRUE_CERT);
    let chain = vec![cert_der(EE_CERT)];
    let pinned = verifier(Some(fingerprint(CA_TRUE_CERT)));
    assert!(verify(&pinned, &leaf, &chain).is_err());
    assert!(matches!(pinned.refusal.get(), Some(Refusal::InvalidTls)));
}

#[test]
fn tampered_self_signature_is_rejected() {
    let mut tampered = pem_der(CA_TRUE_CERT);
    let last = tampered.len().saturating_sub(1);
    tampered[last] ^= 0xFF;
    let leaf = CertificateDer::from(tampered.clone());
    let pin: Fingerprint = Sha256::digest(&tampered).into();
    let pinned = verifier(Some(pin));
    assert!(!pinned.self_signed_ca_leaf_ok(&leaf, UnixTime::now()));
    assert!(verify(&pinned, &leaf, &[]).is_err());
    assert!(matches!(pinned.refusal.get(), Some(Refusal::InvalidTls)));
}

#[test]
fn weak_1024_bit_ca_true_is_rejected() {
    let leaf = cert_der(WEAK_CERT);
    let pinned = verifier(Some(fingerprint(WEAK_CERT)));
    assert!(!pinned.self_signed_ca_leaf_ok(&leaf, UnixTime::now()));
    assert!(verify(&pinned, &leaf, &[]).is_err());
    assert!(matches!(pinned.refusal.get(), Some(Refusal::InvalidTls)));
}

#[test]
fn keyusage_without_digital_signature_is_rejected() {
    let leaf = cert_der(KU_CERTSIGN_ONLY_CERT);
    let pinned = verifier(Some(fingerprint(KU_CERTSIGN_ONLY_CERT)));
    assert!(!pinned.self_signed_ca_leaf_ok(&leaf, UnixTime::now()));
    assert!(verify(&pinned, &leaf, &[]).is_err());
    assert!(matches!(pinned.refusal.get(), Some(Refusal::InvalidTls)));
}

#[test]
fn unknown_critical_extension_is_rejected() {
    let leaf = cert_der(UNKNOWN_CRITICAL_CERT);
    let pinned = verifier(Some(fingerprint(UNKNOWN_CRITICAL_CERT)));
    assert!(!pinned.self_signed_ca_leaf_ok(&leaf, UnixTime::now()));
    assert!(verify(&pinned, &leaf, &[]).is_err());
    assert!(matches!(pinned.refusal.get(), Some(Refusal::InvalidTls)));
}

#[test]
fn not_yet_valid_ca_true_is_rejected() {
    let leaf = cert_der(NOT_YET_VALID_CERT);
    let pinned = verifier(Some(fingerprint(NOT_YET_VALID_CERT)));
    assert!(!pinned.self_signed_ca_leaf_ok(&leaf, UnixTime::now()));
    assert!(verify(&pinned, &leaf, &[]).is_err());
    assert!(matches!(pinned.refusal.get(), Some(Refusal::InvalidTls)));
}

#[test]
fn valid_ca_true_passes_fallback_checks() {
    let leaf = cert_der(CA_TRUE_CERT);
    let pinned = verifier(Some(fingerprint(CA_TRUE_CERT)));
    assert!(pinned.self_signed_ca_leaf_ok(&leaf, UnixTime::now()));
    // The CA:FALSE end-entity cert must not pass the CA fallback; it
    // goes through WebPKI instead.
    let ee_leaf = cert_der(EE_CERT);
    assert!(!pinned.self_signed_ca_leaf_ok(&ee_leaf, UnixTime::now()));
}

#[test]
fn legacy_v1_rsa1024_captures_but_only_without_chain() {
    let leaf = cert_der(LEGACY_V1_CERT);
    let capture = verifier(None);
    assert!(verify(&capture, &leaf, &[]).is_err());
    assert!(matches!(
        capture.refusal.get(),
        Some(Refusal::Pending(pin)) if *pin == fingerprint(LEGACY_V1_CERT)
    ));
    let chained = verifier(None);
    assert!(verify(&chained, &leaf, std::slice::from_ref(&leaf)).is_err());
    assert!(matches!(chained.refusal.get(), Some(Refusal::InvalidTls)));
}

#[test]
fn legacy_v1_rsa1024_pinned_passes_and_wrong_pin_is_refused() {
    let leaf = cert_der(LEGACY_V1_CERT);
    assert!(verify(&verifier(Some(fingerprint(LEGACY_V1_CERT))), &leaf, &[]).is_ok());
    let wrong = verifier(Some([0; 32]));
    assert!(verify(&wrong, &leaf, &[]).is_err());
    assert!(matches!(wrong.refusal.get(), Some(Refusal::Changed)));
}

#[test]
fn legacy_v1_shape_is_not_a_general_weak_key_bypass() {
    // v3 weak 1024-bit CA:TRUE leaf stays refused (see weak_1024_bit test).
    let weak = verifier(None);
    assert!(verify(&weak, &cert_der(WEAK_CERT), &[]).is_err());
    assert!(matches!(weak.refusal.get(), Some(Refusal::InvalidTls)));
}

#[test]
fn legacy_rsa1024_signature_check_accepts_real_and_rejects_tampered() {
    let cert = x509_cert::Certificate::from_der(&pem_der(LEGACY_V1_CERT)).unwrap();
    let key = cert
        .tbs_certificate
        .subject_public_key_info
        .subject_public_key
        .as_bytes()
        .unwrap()
        .to_vec();
    let sig = base64::engine::general_purpose::STANDARD
        .decode(LEGACY_V1_SIG.trim())
        .unwrap();
    assert!(super::legacy_rsa1024_sha256_verify(
        &key,
        b"hello-handshake",
        &sig
    ));
    assert!(!super::legacy_rsa1024_sha256_verify(
        &key,
        b"hello-handshakf",
        &sig
    ));
}

#[test]
fn legacy_v1_rsa1024_tls12_sha2_requires_exact_pin_and_valid_signature() {
    use rustls::{DigitallySignedStruct, SignatureScheme, internal::msgs::codec::Codec};

    let pem = include_str!("testdata/legacy_v1_rsa1024_pss_cert.pem");
    let leaf = cert_der(pem);
    let pinned = verifier(Some(fingerprint(pem)));
    let mut signatures = include_str!("testdata/legacy_v1_rsa1024_pss_sigs.b64").lines();
    let mut decode_signature = |scheme: SignatureScheme| {
        let signature = base64::engine::general_purpose::STANDARD
            .decode(signatures.next().unwrap())
            .unwrap();
        let mut wire = Vec::new();
        scheme.encode(&mut wire);
        wire.extend(u16::try_from(signature.len()).unwrap().to_be_bytes());
        wire.extend(signature);
        DigitallySignedStruct::read_bytes(&wire).unwrap()
    };
    assert!(verify(&pinned, &leaf, &[]).is_ok());
    for scheme in [
        SignatureScheme::RSA_PSS_SHA256,
        SignatureScheme::RSA_PSS_SHA384,
        SignatureScheme::RSA_PKCS1_SHA256,
        SignatureScheme::RSA_PKCS1_SHA384,
        SignatureScheme::RSA_PKCS1_SHA512,
    ] {
        let valid = decode_signature(scheme);
        assert!(
            pinned
                .verify_tls12_signature(b"hello-handshake", &leaf, &valid)
                .is_ok(),
            "{scheme:?}"
        );
        assert!(
            pinned
                .verify_tls12_signature(b"tampered", &leaf, &valid)
                .is_err()
        );
        for pin in [None, Some([0; 32])] {
            assert!(
                verifier(pin)
                    .verify_tls12_signature(b"hello-handshake", &leaf, &valid)
                    .is_err()
            );
        }
        assert!(
            pinned
                .verify_tls13_signature(b"hello-handshake", &leaf, &valid)
                .is_err()
        );
    }
    let wrong_salt = decode_signature(SignatureScheme::RSA_PSS_SHA256);
    assert!(
        pinned
            .verify_tls12_signature(b"hello-handshake", &leaf, &wrong_salt)
            .is_err()
    );
    let mut unsupported = wrong_salt;
    unsupported.scheme = SignatureScheme::RSA_PSS_SHA512;
    assert!(
        pinned
            .verify_tls12_signature(b"hello-handshake", &leaf, &unsupported)
            .is_err()
    );
    assert!(signatures.next().is_none());
}
