use std::time::Duration;

use rustls::pki_types::{CertificateDer, PrivateKeyDer, pem::PemObject};
use sha2::{Digest, Sha256};
use tokio::{
    io::{AsyncBufReadExt, AsyncWriteExt, BufReader},
    net::TcpListener,
    time::Instant,
};
use tokio_rustls::TlsAcceptor;

use crate::read_contract::{
    Credential, DiscoveredIdentity, ExpectedIdentity, Fingerprint, ReadError, ReadOutcome, Role,
    Target,
};

const CERT: &[u8] = include_bytes!("../../../tests/fixtures/tls_probe/probe_cert.pem");
const KEY: &[u8] = include_bytes!("../../../tests/fixtures/tls_probe/probe_key.pem");

fn pin() -> Fingerprint {
    Sha256::digest(CertificateDer::from_pem_slice(CERT).unwrap()).into()
}

enum Reply {
    Status(u16),
    RejectLogin,
    Disconnect,
    Stall,
}

async fn probe(
    approved_pin: Option<Fingerprint>,
    reply: Reply,
) -> (Result<ReadOutcome, ReadError>, usize) {
    let config = rustls::ServerConfig::builder()
        .with_no_client_auth()
        .with_single_cert(
            vec![CertificateDer::from_pem_slice(CERT).unwrap()],
            PrivateKeyDer::from_pem_slice(KEY).unwrap(),
        )
        .unwrap();
    let acceptor = TlsAcceptor::from(std::sync::Arc::new(config));
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let target = Target {
        address: listener.local_addr().unwrap(),
        approved_pin,
        expected: &ExpectedIdentity {
            model: "unknown".into(),
            role: Role::Ap,
            verified_serial: None,
        },
        deadline: Instant::now()
            + if matches!(reply, Reply::Stall) {
                Duration::from_millis(300)
            } else {
                Duration::from_secs(3)
            },
    };
    let mut requests = 0;
    let poll = super::vendors::poll(
        "unknown",
        target,
        &Credential {
            username: "fixture",
            password: "fixture",
        },
    );
    tokio::select! {
        result = poll => (result.map(|(outcome, _)| outcome), requests),
        () = async {
            loop {
                let (socket, _) = listener.accept().await.unwrap();
                let Ok(stream) = acceptor.accept(socket).await else { continue };
                let mut stream = BufReader::new(stream);
                let mut line = String::new();
                if stream.read_line(&mut line).await.unwrap_or_default() == 0 { continue; }
                requests += 1;
                let (code, body) = match reply {
                    Reply::RejectLogin => match (requests, line.trim_end()) {
                        (1 | 2, "GET /api/v1.0/public/device HTTP/1.1") => (200, r#"{"identification":{"family":"wave","model":"Wave-Nano"}}"#),
                        (3, "POST /api/v1.0/user/login HTTP/1.1") => (401, ""),
                        _ => panic!("unexpected vendor request"),
                    },
                    Reply::Status(code) => (code, ""),
                    Reply::Disconnect => continue,
                    Reply::Stall => std::future::pending().await,
                };
                if !matches!(reply, Reply::RejectLogin) {
                    assert!(line.starts_with("GET "), "unexpected login before identification");
                }
                loop {
                    line.clear();
                    if stream.read_line(&mut line).await.unwrap() == 0 || line == "\r\n" { break; }
                    assert!(!line.to_ascii_lowercase().starts_with("authorization:"));
                }
                let response = format!("HTTP/1.1 {code} Test\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len());
                stream.write_all(response.as_bytes()).await.unwrap();
            }
        } => unreachable!(),
        () = tokio::time::sleep(Duration::from_secs(5)) => panic!("discovery exceeded deadline"),
    }
}

#[tokio::test]
async fn trust_pending_and_changed_pin_send_no_http() {
    assert!(
        matches!(probe(None, Reply::Status(404)).await, (Ok(ReadOutcome::TrustPending(found)), 0) if found == pin())
    );
    assert!(matches!(
        probe(Some([0; 32]), Reply::Status(404)).await,
        (Err(ReadError::CertificateChanged), 0)
    ));
}

#[tokio::test]
async fn discovery_stops_on_refusal_and_refuses_a_total_redirect() {
    assert!(matches!(
        probe(Some(pin()), Reply::Status(401)).await,
        (Err(_), 1)
    ));
    // A redirect on a vendor-only path means "not this vendor" (Tachyon
    // switches redirect unknown paths). Discovery tries the four credential-free
    // probes, and a device that redirects every path still fails with Redirect.
    assert!(matches!(
        probe(Some(pin()), Reply::Status(302)).await,
        (Err(ReadError::Redirect), 4)
    ));
}

#[tokio::test]
async fn rejected_wave_login_stops_before_another_vendor() {
    // Discovery and the Wave reader each fetch the public identity before one login.
    assert!(matches!(
        probe(Some(pin()), Reply::RejectLogin).await,
        (Err(ReadError::Authentication), 3)
    ));
}

#[tokio::test]
async fn disconnected_public_probe_stops_before_another_vendor() {
    assert!(matches!(
        probe(Some(pin()), Reply::Disconnect).await,
        (Err(ReadError::Transport), 1)
    ));
}

#[tokio::test]
async fn missing_public_endpoints_never_trigger_login() {
    assert!(matches!(
        probe(Some(pin()), Reply::Status(404)).await,
        (Err(_), 4)
    ));
}

#[tokio::test]
async fn stalled_public_read_expires() {
    assert!(matches!(
        probe(Some(pin()), Reply::Stall).await,
        (Err(ReadError::Deadline), 1)
    ));
}

async fn poll_unknown(
    port: u16,
    role: Role,
) -> Result<(ReadOutcome, Option<DiscoveredIdentity>), ReadError> {
    let target = Target {
        address: ([127, 0, 0, 1], port).into(),
        approved_pin: Some(pin()),
        expected: &ExpectedIdentity {
            model: "unknown".into(),
            role,
            verified_serial: None,
        },
        deadline: Instant::now() + Duration::from_secs(5),
    };
    super::vendors::poll(
        "unknown",
        target,
        &Credential {
            username: "admin",
            password: "fake",
        },
    )
    .await
}

#[tokio::test]
async fn discover_registered_radios_without_vendor_or_model_input() {
    use std::io::BufRead;
    use std::process::{Command, Stdio};

    let mut server = Command::new("python3")
        .args(["-B", "-m", "rust.src.polling.discovery_fake"])
        .current_dir(concat!(env!("CARGO_MANIFEST_DIR"), "/.."))
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let line = std::io::BufReader::new(server.stdout.take().unwrap())
        .lines()
        .next()
        .unwrap()
        .unwrap();
    let ports: std::collections::HashMap<String, u16> = serde_json::from_str(&line).unwrap();
    for (endpoint, vendor, model) in [
        ("mikrotik", "mikrotik", "CHR"),
        ("tachyon", "tachyon", "TNA-301"),
        ("protected", "tachyon", "TNA-301"),
        ("cambium", "cambium", "ePMP AX"),
        ("ubiquiti", "ubiquiti", "Wave-Nano"),
    ] {
        let (result, discovered) = poll_unknown(ports[endpoint], Role::Ap).await.unwrap();
        let discovered = discovered.unwrap();
        assert_eq!(discovered.vendor, vendor);
        assert_eq!(discovered.model, model);
        assert_eq!(
            discovered.role,
            if vendor == "mikrotik" {
                Role::Router
            } else {
                Role::Ap
            }
        );
        let ReadOutcome::Verified { identity, .. } = result else {
            panic!("expected verified {vendor}");
        };
        assert!(!identity.serial.is_empty() && !identity.firmware.is_empty());
        if vendor == "mikrotik" {
            assert_eq!(identity.serial, "chr:Fixture01");
            assert_eq!(identity.firmware, "7.20");
            assert_eq!(identity.interface_macs, ["02:00:00:00:00:aa"]);
            assert_eq!(identity.peers.unwrap().len(), 1);
        }
    }
    assert!(matches!(
        poll_unknown(ports["cpe_router"], Role::Cpe).await,
        Err(ReadError::IdentityMismatch)
    ));
    for endpoint in ["ambiguous", "brand_only", "rejected"] {
        let result = poll_unknown(ports[endpoint], Role::Ap).await;
        assert!(matches!(result, Err(ReadError::Authentication)));
    }
    // This radio challenges every GET. A generic challenge cannot select a vendor.
    for vendor in ["unknown", "tachyon"] {
        let target = Target {
            address: ([127, 0, 0, 1], ports["private"]).into(),
            approved_pin: Some(pin()),
            expected: &ExpectedIdentity {
                model: if vendor == "unknown" {
                    "unknown"
                } else {
                    "TNA-301"
                }
                .into(),
                role: Role::Ap,
                verified_serial: None,
            },
            deadline: Instant::now() + Duration::from_secs(5),
        };
        let result = super::vendors::poll(
            vendor,
            target,
            &Credential {
                username: "fixture",
                password: "fixture",
            },
        )
        .await;
        if vendor == "unknown" {
            assert!(matches!(result, Err(ReadError::Authentication)));
        } else {
            assert!(matches!(result, Ok((ReadOutcome::Verified { .. }, None))));
        }
    }
    assert!(server.wait().unwrap().success());
}
