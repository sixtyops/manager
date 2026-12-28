//! Capture the endpoint fingerprint before device authentication.
//! Only an unavailable TLS endpoint permits first contact over SSH.

use std::{net::IpAddr, net::SocketAddr, time::Duration};

use axum::{
    Extension, Json,
    extract::State,
    http::StatusCode,
    response::{IntoResponse, Response},
};
use serde::Deserialize;
use serde_json::json;
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::TcpStream,
    time::Instant,
};

use crate::{
    auth::InventoryActor,
    read_contract::{Fingerprint, ReadError, tls},
    ssh,
    transport::Transport,
};

const PROBE_TIMEOUT: Duration = Duration::from_secs(5);
pub(crate) const HTTP_PROBE_PORT: u16 = 80;
const HTTP_PROBE_TIMEOUT: Duration = Duration::from_secs(2);

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct ProbeInput {
    ip: String,
}

#[derive(Clone, Copy, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Endpoint {
    pub(crate) ip: IpAddr,
    pub(crate) pin_transport: Transport,
    pub(crate) port: u16,
}

impl Endpoint {
    pub(super) fn checked_transport(self) -> Result<Transport, super::InventoryError> {
        if self.port != self.pin_transport.port() {
            return Err(super::InventoryError::Input);
        }
        Ok(self.pin_transport)
    }
}

pub(super) fn is_forbidden_device_ip(
    ip: IpAddr,
    manager_bind_ip: Option<IpAddr>,
    allow_loopback: bool,
) -> bool {
    let ip = ip.to_canonical();
    let disallowed_special = match ip {
        IpAddr::V4(v4) => {
            v4.is_unspecified() || v4.is_multicast() || v4.is_broadcast() || v4.is_link_local()
        }
        IpAddr::V6(v6) => v6.is_unspecified() || v6.is_multicast() || v6.is_unicast_link_local(),
    };
    if disallowed_special {
        return true;
    }
    !allow_loopback
        && (ip.is_loopback() || manager_bind_ip.map(|bind| bind.to_canonical()) == Some(ip))
}

pub(crate) async fn probe_tls(
    State(inventory): State<super::Inventory>,
    Extension(actor): Extension<InventoryActor>,
    Json(input): Json<ProbeInput>,
) -> Response {
    if !actor.is_admin() {
        return reply(
            StatusCode::FORBIDDEN,
            "Only administrators can probe a device fingerprint.",
        );
    }
    let Ok(ip) = input.ip.parse::<IpAddr>() else {
        return reply(StatusCode::BAD_REQUEST, "Enter a valid radio IP address.");
    };
    if is_forbidden_device_ip(
        ip,
        inventory.manager_bind_ip,
        inventory.allow_loopback_devices,
    ) {
        return reply(StatusCode::BAD_REQUEST, "Enter a valid radio IP address.");
    }
    let pending = sqlx::query_scalar::<_, bool>(concat!(
        "SELECT EXISTS (SELECT 1 FROM devices d WHERE d.ip=? AND ",
        crate::firmware::leases::pending_firmware_recovery!("d.id"),
        ")"
    ))
    .bind(ip.to_canonical().to_string())
    .fetch_one(&inventory.store.database)
    .await;
    match pending {
        Ok(false) => {}
        Ok(true) => {
            return reply(
                StatusCode::CONFLICT,
                "Confirm firmware recovery before probing this device.",
            );
        }
        Err(_) => {
            return reply(
                StatusCode::INTERNAL_SERVER_ERROR,
                "Cannot check firmware recovery.",
            );
        }
    }
    probe_tls_for(
        &input.ip,
        Transport::Tls.port(),
        Transport::Ssh.port(),
        HTTP_PROBE_PORT,
    )
    .await
}

async fn probe_tls_for(ip: &str, tls_port: u16, ssh_port: u16, http_port: u16) -> Response {
    let Ok(ip) = ip.parse::<IpAddr>() else {
        return reply(StatusCode::BAD_REQUEST, "Enter a valid radio IP address.");
    };
    let ip = ip.to_canonical();
    let captured = |pin_transport: Transport, port: u16, fingerprint: Fingerprint| {
        Json(json!({
            "ip": ip,
            "pin_transport": pin_transport,
            "port": port,
            "fingerprint": hex_encode(&fingerprint),
        }))
        .into_response()
    };
    match tls::capture(
        SocketAddr::new(ip, tls_port),
        Instant::now() + PROBE_TIMEOUT,
    )
    .await
    {
        Ok(pin) => return captured(Transport::Tls, tls_port, pin),
        Err(ReadError::Transport | ReadError::Deadline) => (),
        Err(_) => {
            return reply(
                StatusCode::BAD_GATEWAY,
                "TLS verification failed. Check the certificate before retrying.",
            );
        }
    }
    if let Ok(pin) = ssh::capture(
        SocketAddr::new(ip, ssh_port),
        Instant::now() + PROBE_TIMEOUT,
    )
    .await
    {
        return captured(Transport::Ssh, ssh_port, pin);
    }
    if probe_http_reachable(ip, http_port).await {
        (
            StatusCode::BAD_GATEWAY,
            Json(json!({
                "code": "https_disabled",
                "ip": ip,
                "http_reachable": true,
                "detail": "HTTPS (port 443) is disabled on this device, but HTTP (port 80) is responding. Enable HTTPS, then retry.",
            })),
        ).into_response()
    } else {
        (
            StatusCode::BAD_GATEWAY,
            Json(json!({
                "code": "unreachable",
                "ip": ip,
                "http_reachable": false,
                "detail": "Manager could not reach the device over HTTPS or SSH. Check the IP address and network, or add it and trust it later.",
            })),
        ).into_response()
    }
}

/// Unauthenticated HTTP reachability probe. Runs only after HTTPS fails.
/// Sends a minimal credential-free `HEAD /` request over raw TCP and
/// returns `true` only when the peer replies with an `HTTP/` status line.
/// No redirects are followed and no credentials ever leave Manager.
pub(crate) async fn probe_http_reachable(ip: IpAddr, port: u16) -> bool {
    tokio::time::timeout(HTTP_PROBE_TIMEOUT, probe_http_inner(ip, port))
        .await
        .unwrap_or(false)
}

/// Map a failed HTTPS read to `HttpsDisabled` when HTTP still answers.
/// The HTTP probe runs with its own bounded timeout, independent of
/// the caller's deadline. That matters for `Deadline` failures: the
/// HTTPS poll deadline is already expired when the fallback runs, so
/// gating the probe on that deadline would make it dead code.
pub(crate) async fn classify_https_failure(
    ip: IpAddr,
    http_port: u16,
    error: ReadError,
) -> ReadError {
    match error {
        ReadError::Transport | ReadError::Deadline if probe_http_reachable(ip, http_port).await => {
            ReadError::HttpsDisabled
        }
        other => other,
    }
}

async fn probe_http_inner(ip: IpAddr, port: u16) -> bool {
    let host = match ip {
        IpAddr::V6(address) => format!("[{address}]"),
        IpAddr::V4(address) => address.to_string(),
    };
    let request = format!("HEAD / HTTP/1.0\r\nHost: {host}\r\nConnection: close\r\n\r\n");
    let Ok(mut stream) = TcpStream::connect(SocketAddr::new(ip, port)).await else {
        return false;
    };
    if stream.write_all(request.as_bytes()).await.is_err() {
        return false;
    }
    // Read until at least 5 bytes arrive (or EOF): a status line split
    // across tiny TCP segments must not false-negative as unreachable.
    let mut buf = [0_u8; 64];
    let mut filled = 0_usize;
    while filled < 5 {
        match stream.read(&mut buf[filled..]).await {
            Ok(0) | Err(_) => break,
            Ok(read) => filled += read,
        }
    }
    buf[..filled].starts_with(b"HTTP/")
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
        let root = tempfile::tempdir().unwrap();
        let (inventory, _, _) = super::super::tests::inventory(&root).await;
        let response = probe_tls(
            State(inventory.clone()),
            Extension(InventoryActor::for_test()),
            Json(ProbeInput {
                ip: "127.0.0.1".to_owned(),
            }),
        )
        .await;
        assert_eq!(response.status(), StatusCode::FORBIDDEN);

        let response = probe_tls(
            State(inventory),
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
        let response = probe_tls_for("127.0.0.1", port, port, port).await;
        assert_eq!(response.status(), StatusCode::OK);
        let body = to_bytes(response.into_body(), 4096).await.unwrap();
        let parsed: serde_json::Value = serde_json::from_slice(&body).unwrap();
        let expected: Fingerprint = Sha256::digest(pem_der(CERT_PEM)).into();
        assert_eq!(parsed["pin_transport"], "tls");
        assert_eq!(parsed["port"], port);
        assert_eq!(parsed["fingerprint"], hex_encode(&expected));
        server.await.unwrap();
    }

    #[tokio::test]
    async fn unavailable_https_probes_ssh_before_http_without_authentication() {
        let fake = crate::ssh::tests::Fake::default();
        let (addr, pin) = fake.serve("SSH-2.0-ROSSSH").await;
        let http = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        http.set_nonblocking(true).unwrap();
        let response = probe_tls_for(
            "127.0.0.1",
            closed_port().await,
            addr.port(),
            http.local_addr().unwrap().port(),
        )
        .await;
        assert_eq!(response.status(), StatusCode::OK);
        let body = to_bytes(response.into_body(), 4096).await.unwrap();
        let parsed: serde_json::Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(parsed["pin_transport"], "ssh");
        assert_eq!(parsed["port"], addr.port());
        assert_eq!(parsed["fingerprint"], hex_encode(&pin));
        assert_eq!(fake.logins.load(std::sync::atomic::Ordering::Relaxed), 0);
        assert!(
            matches!(http.accept(), Err(error) if error.kind() == std::io::ErrorKind::WouldBlock)
        );
    }

    #[tokio::test]
    async fn probe_reports_unreachable() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        drop(listener);
        let response = probe_tls_for("127.0.0.1", port, port, port).await;
        assert_eq!(response.status(), StatusCode::BAD_GATEWAY);
        let body = to_bytes(response.into_body(), 4096).await.unwrap();
        let parsed: serde_json::Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(parsed["code"], "unreachable");
        assert_eq!(parsed["http_reachable"], false);
        assert_eq!(parsed["ip"], "127.0.0.1");
        assert!(String::from_utf8_lossy(&body).contains("could not reach"));
    }

    async fn closed_port() -> u16 {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        drop(listener);
        port
    }

    /// Spawn a one-shot raw TCP responder on an ephemeral port. Returns the
    /// port and a handle holding the request bytes the probe sent.
    async fn spawn_responder(
        response: &'static [u8],
    ) -> (u16, std::sync::Arc<std::sync::Mutex<Vec<u8>>>) {
        use tokio::io::AsyncWriteExt as _;
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let captured = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let sink = captured.clone();
        tokio::spawn(async move {
            if let Ok((mut stream, _)) = listener.accept().await {
                let mut buf = [0_u8; 512];
                if let Ok(read) = stream.read(&mut buf).await {
                    sink.lock().unwrap().extend_from_slice(&buf[..read]);
                }
                let _ = stream.write_all(response).await;
            }
        });
        (port, captured)
    }

    #[tokio::test]
    async fn probe_reports_https_disabled_when_http_answers() {
        let tls_port = closed_port().await;
        let (http_port, captured) = spawn_responder(b"HTTP/1.1 200 OK\r\n\r\n").await;
        let response = probe_tls_for("127.0.0.1", tls_port, tls_port, http_port).await;
        assert_eq!(response.status(), StatusCode::BAD_GATEWAY);
        let body = to_bytes(response.into_body(), 4096).await.unwrap();
        let parsed: serde_json::Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(parsed["code"], "https_disabled");
        assert_eq!(parsed["http_reachable"], true);
        assert_eq!(parsed["ip"], "127.0.0.1");
        assert!(
            parsed["detail"]
                .as_str()
                .is_some_and(|detail| detail.contains("HTTP (port 80) is responding"))
        );
        let request = String::from_utf8_lossy(&captured.lock().unwrap()).to_lowercase();
        assert!(request.starts_with("head / http/1.0"), "request: {request}");
        assert!(!request.contains("authorization"), "request: {request}");
        assert!(!request.contains("cookie"), "request: {request}");
        assert!(!request.contains("password"), "request: {request}");
    }

    #[tokio::test]
    async fn probe_reports_unreachable_for_non_http_garbage() {
        let tls_port = closed_port().await;
        let (http_port, _captured) = spawn_responder(b"GARBAGE\r\n\r\n").await;
        let response = probe_tls_for("127.0.0.1", tls_port, tls_port, http_port).await;
        let status = response.status();
        let body = to_bytes(response.into_body(), 4096).await.unwrap();
        assert_eq!(status, StatusCode::BAD_GATEWAY);
        let parsed: serde_json::Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(parsed["code"], "unreachable");
        assert_eq!(parsed["http_reachable"], false);
    }

    #[tokio::test]
    async fn classify_maps_transport_and_deadline_to_https_disabled() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let http_port = listener.local_addr().unwrap().port();
        let server = tokio::spawn(async move {
            for _ in 0..2 {
                if let Ok((mut stream, _)) = listener.accept().await {
                    let mut buf = [0_u8; 512];
                    let _ = stream.read(&mut buf).await;
                    let _ = stream.write_all(b"HTTP/1.0 200 OK\r\n\r\n").await;
                }
            }
        });
        let ip = IpAddr::from([127, 0, 0, 1]);
        assert!(matches!(
            classify_https_failure(ip, http_port, ReadError::Transport).await,
            ReadError::HttpsDisabled
        ));
        assert!(matches!(
            classify_https_failure(ip, http_port, ReadError::Deadline).await,
            ReadError::HttpsDisabled
        ));
        // Other errors pass through without probing HTTP.
        assert!(matches!(
            classify_https_failure(ip, http_port, ReadError::Tls).await,
            ReadError::Tls
        ));
        server.await.unwrap();
    }

    #[tokio::test]
    async fn probe_http_reads_status_line_split_across_segments() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let server = tokio::spawn(async move {
            if let Ok((mut stream, _)) = listener.accept().await {
                let mut buf = [0_u8; 512];
                let _ = stream.read(&mut buf).await;
                for chunk in [&b"HT"[..], b"T", b"P/1.0 200 OK\r\n\r\n"] {
                    let _ = stream.write_all(chunk).await;
                    let _ = stream.flush().await;
                }
            }
        });
        assert!(
            probe_http_reachable(IpAddr::from([127, 0, 0, 1]), port).await,
            "status line split across TCP segments must still be detected"
        );
        server.await.unwrap();
    }

    #[test]
    fn forbidden_device_ip_blocks_special_and_non_dev_loopback() {
        let bind = Some(IpAddr::from([127, 0, 0, 1]));
        for blocked in [
            "0.0.0.0",
            "::",
            "169.254.169.254",
            "::ffff:169.254.169.254",
            "fe80::1",
            "224.0.0.1",
            "255.255.255.255",
        ] {
            let ip: IpAddr = blocked.parse().unwrap();
            assert!(is_forbidden_device_ip(ip, bind, false), "{blocked}");
            assert!(is_forbidden_device_ip(ip, bind, true), "{blocked}");
        }
        for loopback in ["127.0.0.1", "::1", "::ffff:127.0.0.1"] {
            let ip: IpAddr = loopback.parse().unwrap();
            assert!(is_forbidden_device_ip(ip, bind, false), "{loopback}");
            assert!(!is_forbidden_device_ip(ip, bind, true), "{loopback}");
        }
        assert!(!is_forbidden_device_ip(
            IpAddr::from([192, 0, 2, 10]),
            bind,
            false
        ));
    }

    #[tokio::test]
    async fn probe_reports_unreachable_when_http_closed() {
        let tls_port = closed_port().await;
        let http_port = closed_port().await;
        let response = probe_tls_for("127.0.0.1", tls_port, tls_port, http_port).await;
        assert_eq!(response.status(), StatusCode::BAD_GATEWAY);
        let body = to_bytes(response.into_body(), 4096).await.unwrap();
        let parsed: serde_json::Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(parsed["code"], "unreachable");
        assert_eq!(parsed["http_reachable"], false);
    }
}
