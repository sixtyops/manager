use std::net::SocketAddr;

use tokio::time::Instant;

use super::{DeviceCredential, PollDevice, PollResult};
use crate::{
    bootstrap::inventory::probe::{HTTP_PROBE_PORT, classify_https_failure},
    read_contract::{
        Credential, DiscoveredIdentity, Fingerprint, ReadError, ReadOutcome, Role, Target, tls,
    },
    transport::Transport,
};

pub(super) async fn classify_failure(
    device: &PollDevice,
    deadline: Instant,
    error: ReadError,
) -> PollResult {
    if device.pin_transport == Transport::Ssh
        || device.vendor.eq_ignore_ascii_case("mikrotik")
        || (device.vendor.eq_ignore_ascii_case("unknown") && !device.can_probe_ssh())
    {
        return PollResult::Failed(error);
    }
    let Ok(ip) = device.ip.parse() else {
        return PollResult::Failed(error);
    };
    if device.can_probe_ssh() && deadline > Instant::now() {
        let port = device
            .ssh_probe_port
            .unwrap_or_else(|| Transport::Ssh.port());
        match crate::ssh::capture(SocketAddr::new(ip, port), deadline).await {
            Ok(pin) => return PollResult::SshTrustPending(pin),
            Err(ReadError::Transport | ReadError::Deadline) => (),
            Err(other) => return PollResult::Failed(other),
        }
    }
    // Keep the credential-free radio warning even when the poll budget ran out.
    let port = device.http_probe_port.unwrap_or(HTTP_PROBE_PORT);
    PollResult::Failed(classify_https_failure(ip, port, error).await)
}

pub(super) async fn read_target(
    device: &PollDevice,
    deadline: Instant,
    approved_pin: Option<Fingerprint>,
    secret: Option<&DeviceCredential>,
) -> Result<(ReadOutcome, Option<DiscoveredIdentity>), ReadError> {
    let ip = device.ip.parse().map_err(|_| ReadError::InvalidResponse)?;
    let port = device
        .target_port
        .unwrap_or_else(|| device.pin_transport.port());
    let credential = Credential {
        username: secret.map_or("", |secret| secret.username.as_str()),
        password: secret.map_or("", |secret| secret.password.as_str()),
    };
    let target = Target {
        address: SocketAddr::new(ip, port),
        approved_pin,
        expected: &device.expected(),
        deadline,
    };
    let poll = on_transport(device, target, &credential);
    super::timeout_at_read(deadline, Box::pin(poll)).await?
}

async fn on_transport(
    device: &PollDevice,
    mut target: Target<'_>,
    credential: &Credential<'_>,
) -> Result<(ReadOutcome, Option<DiscoveredIdentity>), ReadError> {
    if device.can_probe_ssh() && target.approved_pin.is_none() {
        target.deadline = target
            .deadline
            .min(Instant::now() + std::time::Duration::from_secs(5));
    }
    if device.pin_transport == Transport::Tls {
        return poll(&device.vendor, target, credential).await;
    }
    let unknown = device.vendor.eq_ignore_ascii_case("unknown");
    if target.expected.role != Role::Router
        || device.parent_device_id.is_some()
        || !(unknown || device.vendor.eq_ignore_ascii_case("mikrotik"))
    {
        return Err(ReadError::IdentityMismatch);
    }
    let outcome = crate::mikrotik::poll(Transport::Ssh, target, credential).await?;
    let discovered = match &outcome {
        ReadOutcome::Verified { identity, .. } if unknown => Some(DiscoveredIdentity {
            vendor: "mikrotik".to_string(),
            model: identity.model.clone(),
            role: identity.role,
        }),
        _ => None,
    };
    Ok((outcome, discovered))
}

/// Poll one device. Known vendors keep their strict expected-identity checks.
/// Discovery uses one pinned endpoint and one deadline across all public reads.
pub(super) async fn poll(
    vendor: &str,
    target: Target<'_>,
    credential: &Credential<'_>,
) -> Result<(ReadOutcome, Option<DiscoveredIdentity>), ReadError> {
    if vendor.eq_ignore_ascii_case("mikrotik") && target.expected.role != Role::Router {
        return Err(ReadError::IdentityMismatch);
    }
    if target.expected.role == Role::Router
        && target.approved_pin.is_some()
        && !vendor.eq_ignore_ascii_case("mikrotik")
    {
        return Err(ReadError::IdentityMismatch);
    }
    if !vendor.eq_ignore_ascii_case("unknown") {
        return read(vendor, target, credential)
            .await
            .map(|result| (result, None));
    }
    let Some(pin) = target.approved_pin else {
        let pending = tls::capture(target.address, target.deadline).await?;
        return Ok((ReadOutcome::TrustPending(pending), None));
    };
    tokio::time::timeout_at(target.deadline, async {
        let challenge = if target.expected.role == Role::Cpe {
            TachyonChallenge::VendorProtocol
        } else {
            TachyonChallenge::ApprovedDiscovery
        };
        let vendor = identify(target.address, pin, challenge).await?;
        // Peer discovery uses the parent AP's credentials. Stop before router login.
        if vendor == "mikrotik" && target.expected.role == Role::Cpe {
            return Err(ReadError::IdentityMismatch);
        }
        let result = read(vendor, target, credential).await?;
        let ReadOutcome::Verified { identity, .. } = &result else {
            return Err(ReadError::IdentityMismatch);
        };
        let found = DiscoveredIdentity {
            vendor: vendor.to_owned(),
            model: identity.model.clone(),
            role: identity.role,
        };
        Ok((result, Some(found)))
    })
    .await
    .map_err(|_| ReadError::Deadline)?
}

#[derive(Clone, Copy)]
pub(super) enum TachyonChallenge {
    VendorProtocol,
    ApprovedDiscovery,
}

pub(super) async fn identify(
    address: SocketAddr,
    pin: Fingerprint,
    challenge: TachyonChallenge,
) -> Result<&'static str, ReadError> {
    let (client, verifier) = tls::client(Some(pin))?;
    let base = format!("https://{address}");
    // Only a missing endpoint permits another probe. The selected Wave
    // or ePMP reader checks its public identity document before login.
    for (vendor, path) in [
        ("ubiquiti", "/api/v1.0/public/device"),
        ("cambium", "/js/cambium_sku.js"),
    ] {
        let response =
            client
                .get(format!("{base}{path}"))
                .send()
                .await
                .map_err(|_| match verifier.refusal.get() {
                    Some(tls::Refusal::Changed) => ReadError::CertificateChanged,
                    Some(_) => ReadError::Tls,
                    None => ReadError::Transport,
                })?;
        match response.status() {
            reqwest::StatusCode::OK => return Ok(vendor),
            // A redirect on a vendor-only path means "not this vendor": some
            // embedded servers (Tachyon switches) redirect every unknown path.
            // It never identifies a device. The Tachyon probe below still
            // refuses a device that redirects everything, and every
            // authenticated read refuses redirects.
            reqwest::StatusCode::NOT_FOUND => (),
            status if status.is_redirection() => (),
            reqwest::StatusCode::UNAUTHORIZED | reqwest::StatusCode::FORBIDDEN => {
                return Err(ReadError::Authentication);
            }
            _ => return Err(ReadError::InvalidResponse),
        }
    }
    match crate::mikrotik::identify(&client, &base, &verifier).await {
        Ok(true) => return Ok("mikrotik"),
        Ok(false) | Err(ReadError::Redirect) => (),
        Err(error) => return Err(error),
    }
    match challenge {
        TachyonChallenge::VendorProtocol => {
            crate::tachyon_reader::identify(&client, &base, &verifier).await?;
        }
        TachyonChallenge::ApprovedDiscovery => {
            crate::tachyon_reader::identify_for_approved_discovery(&client, &base, &verifier)
                .await?;
        }
    }
    Ok("tachyon")
}

async fn read(
    vendor: &str,
    target: Target<'_>,
    credential: &Credential<'_>,
) -> Result<ReadOutcome, ReadError> {
    match vendor.to_ascii_lowercase().as_str() {
        "mikrotik" => crate::mikrotik::poll(Transport::Tls, target, credential).await,
        "tachyon" => crate::tachyon::poll(target, credential).await,
        "cambium" => crate::cambium::poll(target, credential)
            .await
            .map(|result| result.outcome)
            .map_err(|error| match error {
                crate::cambium::PollError::Read(error) => error,
                crate::cambium::PollError::PasswordChangeRequired
                | crate::cambium::PollError::AccountLocked { .. }
                | crate::cambium::PollError::SessionLimit { .. } => ReadError::Authentication,
                crate::cambium::PollError::IncompleteExport => ReadError::InvalidResponse,
            }),
        "ubiquiti" => crate::ubiquiti::poll(target, credential)
            .await
            .map(|result| match result {
                crate::ubiquiti::WaveReadOutcome::TrustPending(pin) => {
                    ReadOutcome::TrustPending(pin)
                }
                crate::ubiquiti::WaveReadOutcome::Verified {
                    identity,
                    observed_at,
                    ..
                } => ReadOutcome::Verified {
                    identity,
                    observed_at,
                },
            })
            .map_err(|error| match error {
                crate::ubiquiti::WaveReadError::Read(error) => error,
                _ => ReadError::Authentication,
            }),
        _ => Err(ReadError::IdentityMismatch),
    }
}

#[cfg(test)]
mod tests {
    use std::net::{Ipv4Addr, SocketAddr};

    use crate::read_contract::ReadError;

    fn expected() -> crate::read_contract::ExpectedIdentity {
        crate::read_contract::ExpectedIdentity {
            model: String::new(),
            role: crate::read_contract::Role::Ap,
            verified_serial: None,
        }
    }

    #[tokio::test]
    async fn unrecognized_vendor_fails_closed() {
        let expected = expected();
        let result = super::poll(
            "bogus-vendor",
            crate::read_contract::Target {
                address: SocketAddr::from((Ipv4Addr::LOCALHOST, 443)),
                approved_pin: None,
                expected: &expected,
                deadline: tokio::time::Instant::now(),
            },
            &crate::read_contract::Credential {
                username: "",
                password: "",
            },
        )
        .await;
        assert!(matches!(result, Err(ReadError::IdentityMismatch)));
    }

    #[tokio::test]
    async fn pinned_router_never_contacts_a_radio_reader() -> std::io::Result<()> {
        use crate::read_contract::{Credential, ExpectedIdentity, Role, Target};

        let listener = std::net::TcpListener::bind((Ipv4Addr::LOCALHOST, 0))?;
        listener.set_nonblocking(true)?;
        for (vendor, model) in [("tachyon", "TNA-301"), ("unknown", "unknown")] {
            let target = Target {
                address: listener.local_addr()?,
                approved_pin: Some([1; 32]),
                expected: &ExpectedIdentity {
                    model: model.into(),
                    role: Role::Router,
                    verified_serial: None,
                },
                deadline: tokio::time::Instant::now() + std::time::Duration::from_secs(1),
            };
            let credential = Credential {
                username: "",
                password: "",
            };
            let result = super::poll(vendor, target, &credential).await;
            assert!(matches!(result, Err(ReadError::IdentityMismatch)));
            assert!(matches!(
                listener.accept(),
                Err(error) if error.kind() == std::io::ErrorKind::WouldBlock
            ));
        }
        Ok(())
    }

    #[tokio::test]
    async fn unknown_vendor_first_contact_never_verifies_without_trust() {
        let expected = crate::read_contract::ExpectedIdentity {
            model: "unknown".into(),
            role: crate::read_contract::Role::Ap,
            verified_serial: None,
        };
        let result = super::poll(
            "unknown",
            crate::read_contract::Target {
                address: SocketAddr::from((Ipv4Addr::LOCALHOST, 443)),
                approved_pin: None,
                expected: &expected,
                deadline: tokio::time::Instant::now(),
            },
            &crate::read_contract::Credential {
                username: "",
                password: "",
            },
        )
        .await;
        // First contact must stop at trust pending or a transport/TLS error.
        // It must never return a verified identity or fall through as if the
        // placeholder vendor were a known vendor.
        assert!(!matches!(
            result,
            Ok((crate::read_contract::ReadOutcome::Verified { .. }, _))
        ));
        assert!(!matches!(result, Err(ReadError::IdentityMismatch)));
    }

    /// Serve one TLS endpoint that behaves like a Tachyon switch (Xavante):
    /// `/cgi.lua/status` answers 401, every other path answers 302.
    /// With `redirect_all`, every path answers 302.
    #[expect(
        deprecated,
        reason = "The pinned reader uses ring for the static build."
    )]
    async fn xavante(
        status_body: Option<&'static str>,
    ) -> (SocketAddr, crate::read_contract::Fingerprint) {
        use base64::Engine as _;
        use sha2::{Digest, Sha256};
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        fn der(pem: &str) -> Vec<u8> {
            let body: String = pem.lines().filter(|l| !l.starts_with("-----")).collect();
            base64::engine::general_purpose::STANDARD
                .decode(body)
                .unwrap()
        }
        let cert = der(include_str!(
            "../devices/read_contract/tls/testdata/ee_cert.pem"
        ));
        let key = der(include_str!(
            "../devices/read_contract/tls/testdata/ee_key.pem"
        ));
        let pin: crate::read_contract::Fingerprint = Sha256::digest(&cert).into();
        let tls = rustls::ServerConfig::builder_with_provider(std::sync::Arc::new(
            rustls::crypto::ring::default_provider(),
        ))
        .with_safe_default_protocol_versions()
        .unwrap()
        .with_no_client_auth()
        .with_single_cert(
            vec![rustls::pki_types::CertificateDer::from(cert)],
            rustls::pki_types::PrivateKeyDer::try_from(key).unwrap(),
        )
        .unwrap();
        let acceptor = tokio_rustls::TlsAcceptor::from(std::sync::Arc::new(tls));
        let listener = tokio::net::TcpListener::bind((Ipv4Addr::LOCALHOST, 0))
            .await
            .unwrap();
        let address = listener.local_addr().unwrap();
        tokio::spawn(async move {
            while let Ok((stream, _)) = listener.accept().await {
                let acceptor = acceptor.clone();
                tokio::spawn(async move {
                    let Ok(mut stream) = acceptor.accept(stream).await else {
                        return;
                    };
                    let mut request = Vec::new();
                    let mut chunk = [0_u8; 1024];
                    while !request.windows(4).any(|w| w == b"\r\n\r\n") {
                        match stream.read(&mut chunk).await {
                            Ok(0) | Err(_) => return,
                            Ok(n) => request.extend_from_slice(&chunk[..n]),
                        }
                    }
                    let line = String::from_utf8_lossy(&request);
                    let path = line.split_whitespace().nth(1).unwrap_or("");
                    let reply = if let Some(body) = status_body
                        && path.starts_with("/cgi.lua/status")
                    {
                        format!(
                            "HTTP/1.1 401 Unauthorized\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                            body.len()
                        )
                    } else {
                        "HTTP/1.1 302 Found\r\nLocation: index.html?h=1\r\nContent-Length: 8\r\nConnection: close\r\n\r\nredirect".to_owned()
                    };
                    let _ = stream.write_all(reply.as_bytes()).await;
                    let _ = stream.shutdown().await;
                });
            }
        });
        (address, pin)
    }

    #[tokio::test]
    async fn discovery_identifies_a_tachyon_switch_that_redirects_unknown_paths() {
        let (address, pin) =
            xavante(Some(r#"{"statusCode":401,"description":"Unauthorized"}"#)).await;
        let vendor = tokio::time::timeout(
            std::time::Duration::from_secs(10),
            super::identify(address, pin, super::TachyonChallenge::VendorProtocol),
        )
        .await
        .unwrap();
        assert!(matches!(vendor, Ok("tachyon")));
    }

    #[tokio::test]
    async fn discovery_still_refuses_a_device_that_redirects_everything() {
        let (address, pin) = xavante(None).await;
        let vendor = tokio::time::timeout(
            std::time::Duration::from_secs(10),
            super::identify(address, pin, super::TachyonChallenge::VendorProtocol),
        )
        .await
        .unwrap();
        assert!(matches!(vendor, Err(ReadError::Redirect)));
    }

    #[tokio::test]
    async fn generic_unauthorized_response_does_not_identify_tachyon() {
        let (address, pin) = xavante(Some(r#"{"error":"Unauthorized"}"#)).await;
        assert!(matches!(
            super::identify(address, pin, super::TachyonChallenge::VendorProtocol).await,
            Err(ReadError::Authentication)
        ));
    }

    #[tokio::test]
    async fn authenticated_tachyon_read_still_refuses_a_redirect() {
        use crate::read_contract::{Credential, ExpectedIdentity, Role, Target};

        let (address, pin) = xavante(None).await;
        let expected = ExpectedIdentity {
            model: "TNS-100".into(),
            role: Role::Switch,
            verified_serial: None,
        };
        let target = Target {
            address,
            approved_pin: Some(pin),
            expected: &expected,
            deadline: tokio::time::Instant::now() + std::time::Duration::from_secs(10),
        };
        let credential = Credential {
            username: "u",
            password: "p",
        };
        let result = super::poll("tachyon", target, &credential).await;
        assert!(matches!(result, Err(ReadError::Redirect)));
    }
}
