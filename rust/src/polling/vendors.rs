use crate::read_contract::{
    Credential, DiscoveredIdentity, Identity, ReadError, ReadOutcome, Target,
};

/// Poll one device. Known vendors keep their strict expected-identity checks.
/// A placeholder `unknown` vendor enters the discovery path instead: first
/// contact stops at the TLS handshake, and a trusted radio is probed with the
/// read-only vendor readers until one verifies its identity.
pub(super) async fn poll(
    vendor: &str,
    target: Target<'_>,
    credential: &Credential<'_>,
) -> Result<(ReadOutcome, Option<DiscoveredIdentity>), ReadError> {
    match vendor.to_ascii_lowercase().as_str() {
        "tachyon" => crate::tachyon::poll(target, credential)
            .await
            .map(|outcome| (outcome, None)),
        "cambium" => crate::cambium::poll(target, credential)
            .await
            .map(|result| (result.outcome, None))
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
                    (ReadOutcome::TrustPending(pin), None)
                }
                crate::ubiquiti::WaveReadOutcome::Verified {
                    identity,
                    observed_at,
                    ..
                } => (
                    ReadOutcome::Verified {
                        identity,
                        observed_at,
                    },
                    None,
                ),
            })
            .map_err(|error| match error {
                crate::ubiquiti::WaveReadError::Read(error) => error,
                _ => ReadError::Authentication,
            }),
        "unknown" => discover(target, credential).await,
        _ => Err(ReadError::IdentityMismatch),
    }
}

fn probe_target<'a>(target: &Target<'a>) -> Target<'a> {
    Target {
        address: target.address,
        approved_pin: target.approved_pin,
        expected: target.expected,
        deadline: target.deadline,
    }
}

fn discovered(vendor: &str, identity: &Identity) -> DiscoveredIdentity {
    DiscoveredIdentity {
        vendor: vendor.to_string(),
        model: identity.model.clone(),
        role: identity.role,
    }
}

async fn discover(
    target: Target<'_>,
    credential: &Credential<'_>,
) -> Result<(ReadOutcome, Option<DiscoveredIdentity>), ReadError> {
    if target.approved_pin.is_none() {
        // First contact: the Tachyon reader performs only the TLS handshake
        // when no pin is approved and never sends credentials. Its refusal
        // carries the presented fingerprint for operator approval.
        return crate::tachyon::poll(probe_target(&target), credential)
            .await
            .map(|outcome| (outcome, None));
    }

    match crate::tachyon::poll(probe_target(&target), credential).await {
        Ok(ReadOutcome::Verified {
            identity,
            observed_at,
        }) => {
            let found = discovered("tachyon", &identity);
            return Ok((
                ReadOutcome::Verified {
                    identity,
                    observed_at,
                },
                Some(found),
            ));
        }
        Ok(outcome) => return Ok((outcome, None)),
        Err(ReadError::CertificateChanged) => return Err(ReadError::CertificateChanged),
        Err(_) => {}
    }

    match crate::cambium::poll(probe_target(&target), credential).await {
        Ok(result) => {
            if let ReadOutcome::Verified { identity, .. } = &result.outcome {
                let found = discovered("cambium", identity);
                return Ok((result.outcome, Some(found)));
            }
            // Non-verified outcome (for example `TrustPending`): fall
            // through and try the Ubiquiti probe.
        }
        Err(crate::cambium::PollError::Read(ReadError::CertificateChanged)) => {
            return Err(ReadError::CertificateChanged);
        }
        Err(_) => {}
    }

    match crate::ubiquiti::poll(probe_target(&target), credential).await {
        Ok(crate::ubiquiti::WaveReadOutcome::Verified {
            identity,
            observed_at,
            ..
        }) => {
            let found = discovered("ubiquiti", &identity);
            Ok((
                ReadOutcome::Verified {
                    identity,
                    observed_at,
                },
                Some(found),
            ))
        }
        Ok(crate::ubiquiti::WaveReadOutcome::TrustPending(pin)) => {
            Ok((ReadOutcome::TrustPending(pin), None))
        }
        Err(crate::ubiquiti::WaveReadError::Read(ReadError::CertificateChanged)) => {
            Err(ReadError::CertificateChanged)
        }
        Err(_) => Err(ReadError::IdentityMismatch),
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
