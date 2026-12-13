use std::{future::Future, pin::Pin};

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

/// One discovery step. `Ok(Some(..))` stops with that outcome,
/// `Ok(None)` falls through to the next reader, and `Err(..)` stops with
/// that error.
type DiscoveryStep = Result<Option<(ReadOutcome, Option<DiscoveredIdentity>)>, ReadError>;
type DiscoveryFuture<'a> = Pin<Box<dyn Future<Output = DiscoveryStep> + Send + 'a>>;
type DiscoveryReader =
    dyn for<'a> Fn(Target<'a>, &'a Credential<'a>) -> DiscoveryFuture<'a> + Send + Sync;

fn tachyon_discovery<'a>(
    target: Target<'a>,
    credential: &'a Credential<'a>,
) -> DiscoveryFuture<'a> {
    Box::pin(async move {
        match crate::tachyon::poll(target, credential).await {
            Ok(ReadOutcome::Verified {
                identity,
                observed_at,
            }) => {
                let found = discovered("tachyon", &identity);
                Ok(Some((
                    ReadOutcome::Verified {
                        identity,
                        observed_at,
                    },
                    Some(found),
                )))
            }
            Ok(outcome) => Ok(Some((outcome, None))),
            // The device was reached and rejected the credentials (or the
            // certificate changed). Stop here: never spray the same
            // credentials at the remaining vendor readers.
            Err(error @ (ReadError::Authentication | ReadError::CertificateChanged)) => Err(error),
            Err(_) => Ok(None),
        }
    })
}

fn cambium_discovery<'a>(
    target: Target<'a>,
    credential: &'a Credential<'a>,
) -> DiscoveryFuture<'a> {
    Box::pin(async move {
        match crate::cambium::poll(target, credential).await {
            Ok(result) => {
                if let ReadOutcome::Verified { identity, .. } = &result.outcome {
                    let found = discovered("cambium", identity);
                    Ok(Some((result.outcome, Some(found))))
                } else {
                    // Non-verified outcome (for example `TrustPending`):
                    // fall through and try the Ubiquiti probe.
                    Ok(None)
                }
            }
            Err(crate::cambium::PollError::Read(
                error @ (ReadError::Authentication | ReadError::CertificateChanged),
            )) => Err(error),
            // These outcomes mean the device rejected or locked the
            // credentials. Stop instead of spraying them at the next reader.
            Err(
                crate::cambium::PollError::PasswordChangeRequired
                | crate::cambium::PollError::AccountLocked { .. }
                | crate::cambium::PollError::SessionLimit { .. },
            ) => Err(ReadError::Authentication),
            Err(_) => Ok(None),
        }
    })
}

fn ubiquiti_discovery<'a>(
    target: Target<'a>,
    credential: &'a Credential<'a>,
) -> DiscoveryFuture<'a> {
    Box::pin(async move {
        match crate::ubiquiti::poll(target, credential).await {
            Ok(crate::ubiquiti::WaveReadOutcome::Verified {
                identity,
                observed_at,
                ..
            }) => {
                let found = discovered("ubiquiti", &identity);
                Ok(Some((
                    ReadOutcome::Verified {
                        identity,
                        observed_at,
                    },
                    Some(found),
                )))
            }
            Ok(crate::ubiquiti::WaveReadOutcome::TrustPending(pin)) => {
                Ok(Some((ReadOutcome::TrustPending(pin), None)))
            }
            Err(crate::ubiquiti::WaveReadError::Read(
                error @ (ReadError::Authentication | ReadError::CertificateChanged),
            )) => Err(error),
            Err(_) => Ok(None),
        }
    })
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
    discover_with(
        &target,
        credential,
        &tachyon_discovery,
        &cambium_discovery,
        &ubiquiti_discovery,
    )
    .await
}

/// Try each reader in order. Stop on the first outcome or stop error;
/// fall through only on `Ok(None)`, which includes transport and other
/// errors that never reached credential authentication.
async fn discover_with(
    target: &Target<'_>,
    credential: &Credential<'_>,
    tachyon: &DiscoveryReader,
    cambium: &DiscoveryReader,
    ubiquiti: &DiscoveryReader,
) -> Result<(ReadOutcome, Option<DiscoveredIdentity>), ReadError> {
    for reader in [tachyon, cambium, ubiquiti] {
        match reader(probe_target(target), credential).await {
            Ok(Some(found)) => return Ok(found),
            Ok(None) => {}
            Err(error) => return Err(error),
        }
    }
    Err(ReadError::IdentityMismatch)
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

    fn pinned_target(
        expected: &crate::read_contract::ExpectedIdentity,
    ) -> crate::read_contract::Target<'_> {
        crate::read_contract::Target {
            address: SocketAddr::from((Ipv4Addr::LOCALHOST, 443)),
            approved_pin: Some([1; 32]),
            expected,
            deadline: tokio::time::Instant::now(),
        }
    }

    #[tokio::test]
    async fn discover_stops_on_authentication_without_trying_other_vendors() {
        use std::sync::{
            Arc,
            atomic::{AtomicUsize, Ordering},
        };

        let expected = expected();
        let target = pinned_target(&expected);
        let credential = crate::read_contract::Credential {
            username: "user",
            password: "password",
        };
        let cambium_calls = Arc::new(AtomicUsize::new(0));
        let cambium_count = cambium_calls.clone();
        let ubiquiti_calls = Arc::new(AtomicUsize::new(0));
        let ubiquiti_count = ubiquiti_calls.clone();
        let tachyon: &super::DiscoveryReader =
            &|_target, _credential| Box::pin(async move { Err(ReadError::Authentication) });
        let cambium: &super::DiscoveryReader = &move |_target, _credential| {
            cambium_count.fetch_add(1, Ordering::SeqCst);
            Box::pin(async move { Ok(None) })
        };
        let ubiquiti: &super::DiscoveryReader = &move |_target, _credential| {
            ubiquiti_count.fetch_add(1, Ordering::SeqCst);
            Box::pin(async move { Ok(None) })
        };
        let result = super::discover_with(&target, &credential, tachyon, cambium, ubiquiti).await;
        assert!(matches!(result, Err(ReadError::Authentication)));
        assert_eq!(cambium_calls.load(Ordering::SeqCst), 0);
        assert_eq!(ubiquiti_calls.load(Ordering::SeqCst), 0);
    }

    #[tokio::test]
    async fn discover_falls_through_transport_errors_to_the_next_vendor() {
        use std::sync::{
            Arc,
            atomic::{AtomicUsize, Ordering},
        };

        let expected = expected();
        let target = pinned_target(&expected);
        let credential = crate::read_contract::Credential {
            username: "user",
            password: "password",
        };
        let ubiquiti_calls = Arc::new(AtomicUsize::new(0));
        let ubiquiti_count = ubiquiti_calls.clone();
        let tachyon: &super::DiscoveryReader =
            &|_target, _credential| Box::pin(async move { Ok(None) });
        let cambium: &super::DiscoveryReader = &|_target, _credential| {
            Box::pin(async move {
                let identity = crate::read_contract::Identity {
                    model: "ePMP 4600".into(),
                    serial: "cambium-serial".into(),
                    role: crate::read_contract::Role::Cpe,
                    firmware: "fixture".into(),
                    interface_macs: Vec::new(),
                    peers: None,
                };
                let found = super::discovered("cambium", &identity);
                Ok(Some((
                    crate::read_contract::ReadOutcome::Verified {
                        identity,
                        observed_at: jiff::Timestamp::now(),
                    },
                    Some(found),
                )))
            })
        };
        let ubiquiti: &super::DiscoveryReader = &move |_target, _credential| {
            ubiquiti_count.fetch_add(1, Ordering::SeqCst);
            Box::pin(async move { Ok(None) })
        };
        let (outcome, found) =
            super::discover_with(&target, &credential, tachyon, cambium, ubiquiti)
                .await
                .unwrap();
        assert!(matches!(
            outcome,
            crate::read_contract::ReadOutcome::Verified { .. }
        ));
        assert_eq!(found.map(|found| found.vendor), Some("cambium".to_string()));
        assert_eq!(ubiquiti_calls.load(Ordering::SeqCst), 0);
    }
}
