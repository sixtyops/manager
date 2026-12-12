use crate::read_contract::{Credential, ReadError, ReadOutcome, Target};

pub(super) async fn poll(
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

    #[tokio::test]
    async fn unknown_vendor_fails_closed() {
        let expected = crate::read_contract::ExpectedIdentity {
            model: String::new(),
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
        assert!(matches!(result, Err(ReadError::IdentityMismatch)));
    }
}
