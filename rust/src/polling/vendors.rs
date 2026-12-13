use crate::read_contract::{Credential, DiscoveredIdentity, ReadError, ReadOutcome, Target, tls};

/// Poll one device. Known vendors keep their strict expected-identity checks.
/// Discovery uses one pinned endpoint and one deadline across all public reads.
pub(super) async fn poll(
    vendor: &str,
    target: Target<'_>,
    credential: &Credential<'_>,
) -> Result<(ReadOutcome, Option<DiscoveredIdentity>), ReadError> {
    if target.expected.role == crate::read_contract::Role::Router && target.approved_pin.is_some() {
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
        let vendor = identify(target.address, pin).await?;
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

async fn identify(
    address: std::net::SocketAddr,
    pin: crate::read_contract::Fingerprint,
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
            reqwest::StatusCode::NOT_FOUND => (),
            reqwest::StatusCode::UNAUTHORIZED | reqwest::StatusCode::FORBIDDEN => {
                return Err(ReadError::Authentication);
            }
            status if status.is_redirection() => return Err(ReadError::Redirect),
            _ => return Err(ReadError::InvalidResponse),
        }
    }
    crate::tachyon_reader::identify(&client, &base, &verifier).await?;
    Ok("tachyon")
}

async fn read(
    vendor: &str,
    target: Target<'_>,
    credential: &Credential<'_>,
) -> Result<ReadOutcome, ReadError> {
    match vendor.to_ascii_lowercase().as_str() {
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
}
