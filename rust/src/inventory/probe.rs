//! Read-only TLS certificate probe for the inline trust flow.
//!
//! The probe performs only a TLS handshake. The pin-capture verifier
//! rejects the handshake before any HTTP request is sent, so no
//! credentials ever leave Manager during a probe.

use std::{net::IpAddr, net::SocketAddr, time::Duration};

use axum::{
    Extension, Json,
    http::StatusCode,
    response::{IntoResponse, Response},
};
use serde::Deserialize;
use serde_json::json;
use tokio::time::Instant;

use crate::{
    auth::InventoryActor,
    read_contract::{Credential, ExpectedIdentity, Fingerprint, ReadOutcome, Role, Target},
    tachyon,
};

const PROBE_TIMEOUT: Duration = Duration::from_secs(5);
const PROBE_PORT: u16 = 443;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct ProbeInput {
    ip: String,
}

pub(crate) async fn probe_tls(
    Extension(actor): Extension<InventoryActor>,
    Json(input): Json<ProbeInput>,
) -> Response {
    if !actor.is_admin() {
        return reply(
            StatusCode::FORBIDDEN,
            "Only administrators can probe a radio certificate.",
        );
    }
    probe_tls_for(&input.ip, PROBE_PORT).await
}

async fn probe_tls_for(ip: &str, port: u16) -> Response {
    let Ok(ip) = ip.parse::<IpAddr>() else {
        return reply(StatusCode::BAD_REQUEST, "Enter a valid radio IP address.");
    };
    match probe_tls_cert(ip, port).await {
        Ok(fingerprint) => Json(json!({
            "ip": ip.to_canonical().to_string(),
            "fingerprint": hex_encode(&fingerprint),
        }))
        .into_response(),
        Err(()) => reply(
            StatusCode::BAD_GATEWAY,
            "Manager could not reach the radio to read its certificate. Check the IP address and network, or add the radio and trust it later.",
        ),
    }
}

fn reply(status: StatusCode, detail: &str) -> Response {
    (status, Json(json!({ "detail": detail }))).into_response()
}

/// Parse a 64-character hex SHA-256 fingerprint into 32 bytes.
pub(crate) fn parse_fingerprint(value: &str) -> Option<Fingerprint> {
    let hex = value.as_bytes();
    if hex.len() != 64 || !hex.iter().all(u8::is_ascii_hexdigit) {
        return None;
    }
    let mut pin = [0; 32];
    for (pair, byte) in hex.as_chunks::<2>().0.iter().zip(&mut pin) {
        let digits = std::str::from_utf8(pair).ok()?;
        *byte = u8::from_str_radix(digits, 16).ok()?;
    }
    Some(pin)
}

pub(crate) fn hex_encode(pin: &Fingerprint) -> String {
    use std::fmt::Write as _;
    pin.iter().fold(String::with_capacity(64), |mut out, byte| {
        let _ = write!(out, "{byte:02x}");
        out
    })
}

/// Capture the certificate fingerprint at `ip:port` with a bounded
/// handshake only. Empty credentials are never sent because the
/// verifier stops the handshake before any HTTP request.
pub(crate) async fn probe_tls_cert(ip: IpAddr, port: u16) -> Result<Fingerprint, ()> {
    let expected = ExpectedIdentity {
        model: "unknown".to_owned(),
        role: Role::Ap,
        verified_serial: None,
    };
    let target = Target {
        address: SocketAddr::new(ip, port),
        approved_pin: None,
        expected: &expected,
        deadline: Instant::now() + PROBE_TIMEOUT,
    };
    let credential = Credential {
        username: "",
        password: "",
    };
    match tachyon::poll(target, &credential).await {
        Ok(ReadOutcome::TrustPending(pin)) => Ok(pin),
        _ => Err(()),
    }
}

#[cfg(test)]
mod tests {
    use axum::body::to_bytes;
    use sha2::{Digest, Sha256};
    use tokio::{io::AsyncReadExt, net::TcpListener};

    use super::*;
    use crate::auth::InventoryActor;

    const CERT_PEM: &str = include_str!("../../../tests/fixtures/tls_probe/probe_cert.pem");
    const KEY_PEM: &str = include_str!("../../../tests/fixtures/tls_probe/probe_key.pem");

    fn pem_der(pem: &str) -> Vec<u8> {
        use base64::Engine as _;
        let body: String = pem
            .lines()
            .filter(|line| !line.starts_with("-----"))
            .collect();
        base64::engine::general_purpose::STANDARD
            .decode(body)
            .unwrap()
    }

    #[test]
    fn fingerprint_parser_accepts_only_64_hex() {
        let valid = "ab".repeat(32);
        assert_eq!(parse_fingerprint(&valid), Some([0xab; 32]));
        assert_eq!(parse_fingerprint(&"AB".repeat(32)), Some([0xab; 32]));
        assert!(parse_fingerprint("ab").is_none());
        assert!(parse_fingerprint(&"zz".repeat(32)).is_none());
        assert!(parse_fingerprint(&format!("{} ", "ab".repeat(32))).is_none());
    }

    #[tokio::test]
    async fn probe_rejects_non_admin_and_invalid_ip() {
        let response = probe_tls(
            Extension(InventoryActor::for_test()),
            Json(ProbeInput {
                ip: "127.0.0.1".to_owned(),
            }),
        )
        .await;
        assert_eq!(response.status(), StatusCode::FORBIDDEN);

        let response = probe_tls(
            Extension(InventoryActor::admin_for_test()),
            Json(ProbeInput {
                ip: "not-an-ip".to_owned(),
            }),
        )
        .await;
        assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    }

    #[tokio::test]
    async fn probe_captures_fingerprint_without_sending_http() {
        let certs: Vec<_> = [pem_der(CERT_PEM)]
            .iter()
            .map(|der| rustls::pki_types::CertificateDer::from(der.clone()))
            .collect();
        let key = rustls::pki_types::PrivateKeyDer::try_from(pem_der(KEY_PEM)).unwrap();
        let mut config = rustls::ServerConfig::builder_with_protocol_versions(&[
            &rustls::version::TLS13,
            &rustls::version::TLS12,
        ])
        .with_no_client_auth()
        .with_single_cert(certs, key)
        .unwrap();
        config.alpn_protocols = vec![b"http/1.1".to_vec()];
        let acceptor = tokio_rustls::TlsAcceptor::from(std::sync::Arc::new(config));
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let server = tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            match acceptor.accept(stream).await {
                Ok(mut tls) => {
                    let mut buf = [0_u8; 64];
                    let read = tls.read(&mut buf).await.unwrap_or(0);
                    assert_eq!(read, 0, "probe must not send HTTP bytes");
                    0_usize
                }
                Err(_) => 0_usize,
            }
        });
        let pin = probe_tls_cert(IpAddr::from([127, 0, 0, 1]), port)
            .await
            .unwrap();
        let expected: Fingerprint = Sha256::digest(pem_der(CERT_PEM)).into();
        assert_eq!(pin, expected);
        assert_eq!(hex_encode(&pin).len(), 64);
        server.await.unwrap();
    }

    #[tokio::test]
    async fn probe_reports_unreachable() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        drop(listener);
        let response = probe_tls_for("127.0.0.1", port).await;
        assert_eq!(response.status(), StatusCode::BAD_GATEWAY);
        let body = to_bytes(response.into_body(), 4096).await.unwrap();
        assert!(String::from_utf8_lossy(&body).contains("could not reach"));
    }
}
