use super::read::{Resource, cli_links, property};
use crate::read_contract::{ExpectedIdentity, ReadError, Role};

fn discovery() -> ExpectedIdentity {
    ExpectedIdentity {
        model: "unknown".into(),
        role: Role::Ap,
        verified_serial: None,
    }
}

#[test]
fn chr_cli_preserves_identity_across_versions() -> Result<(), ReadError> {
    for version in ["6.49.18 (long-term)", "7.20 (stable)"] {
        let resource = format!(
            "version: {version}\r\n  board-name: CHR QEMU Standard PC\r\n platform: MikroTik\r\n"
        );
        let identity = Resource::cli(&resource)?.verify(&discovery())?.identity(
            property(" system-id: Fixture01\r\n level: free", "system-id")?,
            &discovery(),
        )?;
        assert_eq!(identity.model, "CHR");
        assert_eq!(identity.role, Role::Router);
        assert_eq!(identity.serial, "chr:Fixture01");
        assert!(version.starts_with(&identity.firmware));
    }
    Ok(())
}

#[test]
fn wrong_platform_version_model_role_or_serial_stops_the_read() -> Result<(), ReadError> {
    let valid = "version: 7.20\nplatform: MikroTik\nboard-name: CHR";
    for (old, replacement) in [("MikroTik", "SwOS"), ("7.20", "5.28"), ("CHR", "other")] {
        assert!(
            Resource::cli(&valid.replace(old, replacement))?
                .verify(&discovery())
                .is_err()
        );
    }
    assert!(
        Resource::cli(valid)?
            .verify(&ExpectedIdentity {
                model: "CHR".into(),
                ..discovery()
            })
            .is_err()
    );
    let expected = ExpectedIdentity {
        model: "chr".into(),
        role: Role::Router,
        verified_serial: Some("chr:first".into()),
    };
    assert!(matches!(
        Resource::cli(valid)?
            .verify(&expected)?
            .identity("second", &expected),
        Err(ReadError::IdentityMismatch)
    ));
    assert!(property("system-id: a\nsystem-id: b", "system-id").is_err());
    assert!(property("software-id: fallback", "system-id").is_err());
    Ok(())
}

#[test]
fn terse_records_ignore_quoted_and_invalid_addresses() {
    let (macs, peers) = cli_links(
        "0 R name=\"ether mac-address=02:00:00:00:00:01 fake\" mac-address=02:00:00:00:00:AA\r\n1 mac-address=00:00:00:00:00:00",
        "0 address=192.0.2.4 mac-address=02:00:00:00:01:11\r\n1 mac-address=ff:ff:ff:ff:ff:ff",
    );
    assert_eq!(macs, ["02:00:00:00:00:aa"]);
    assert_eq!(peers.len(), 1);
    assert_eq!(peers[0].ipv4.as_deref(), Some("192.0.2.4"));
    assert_eq!(peers[0].mac, "02:00:00:00:01:11");
}

#[tokio::test]
async fn ssh_only_chr_requires_host_key_then_reads_v6_and_v7() -> Result<(), ReadError> {
    use crate::read_contract::{Credential, ReadOutcome, Target};
    use crate::transport::Transport;
    use std::sync::atomic::Ordering;
    use tokio::time::Instant;

    use crate::ssh::tests::Fake;
    for (fake, version) in [(Fake::routeros(), "6.49.18"), (Fake::routeros_v7(), "7.20")] {
        let (address, pin) = fake.serve("SSH-2.0-ROSSSH").await;
        let expected = discovery();
        let target = |approved_pin| Target {
            address,
            approved_pin,
            expected: &expected,
            deadline: Instant::now() + std::time::Duration::from_secs(5),
        };
        let fixture = Credential {
            username: "fixture",
            password: "fixture",
        };
        assert!(
            matches!(super::poll(Transport::Ssh, target(None), &fixture).await?,
        ReadOutcome::TrustPending(found) if found == pin)
        );
        assert_eq!(fake.logins.load(Ordering::Relaxed), 0);
        let ReadOutcome::Verified { identity, .. } =
            super::poll(Transport::Ssh, target(Some(pin)), &fixture).await?
        else {
            return Err(ReadError::IdentityMismatch);
        };
        assert_eq!(identity.model, "CHR");
        assert_eq!(identity.serial, "chr:FixtureSSH");
        assert_eq!(identity.firmware, version);
        assert_eq!(identity.interface_macs, ["02:00:00:00:00:aa"]);
        assert_eq!(identity.peers.as_ref().map(Vec::len), Some(1));
    }
    Ok(())
}

#[tokio::test]
async fn tls_transport_is_rejected_before_connecting() {
    use crate::read_contract::{Credential, Target};
    use crate::transport::Transport;
    use tokio::time::Instant;

    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    listener.set_nonblocking(true).unwrap();
    let address = listener.local_addr().unwrap();
    let expected = ExpectedIdentity {
        model: "CHR".into(),
        role: Role::Router,
        verified_serial: None,
    };
    let fixture = Credential {
        username: "fixture",
        password: "fixture",
    };
    for approved_pin in [None, Some([0xAB; 32])] {
        let target = Target {
            address,
            approved_pin,
            expected: &expected,
            deadline: Instant::now() + std::time::Duration::from_secs(5),
        };
        assert!(matches!(
            super::poll(Transport::Tls, target, &fixture).await,
            Err(ReadError::IdentityMismatch)
        ));
    }
    assert!(matches!(
        listener.accept(),
        Err(err) if err.kind() == std::io::ErrorKind::WouldBlock
    ));
}
