use std::{
    io::{BufRead, BufReader},
    net::SocketAddr,
    process::{Command, Stdio},
    sync::atomic::Ordering,
    time::Duration,
};

use super::*;
use crate::{
    read_contract::{ExpectedIdentity, Fingerprint, Role, tls},
    ssh::tests::Fake,
};
use tokio::time::Instant;

fn expected(serial: &str) -> ExpectedIdentity {
    ExpectedIdentity {
        model: "CHR".into(),
        role: Role::Router,
        verified_serial: Some(serial.to_owned()),
    }
}

fn target(address: SocketAddr, pin: Fingerprint, identity: &ExpectedIdentity) -> Target<'_> {
    Target {
        address,
        approved_pin: Some(pin),
        expected: identity,
        deadline: Instant::now() + Duration::from_secs(5),
    }
}

fn fixture() -> Credential<'static> {
    Credential {
        username: "",
        password: "",
    }
}

fn check(data: Map<String, Value>) {
    let matches_expected = Value::Object(data)
        == serde_json::json!({
            "_manager_vendor":"mikrotik", "native":{
                "snmp":{"enabled":true, "location":"Lab West"}, "ip":{"ip-forward":true}
            }
        });
    assert!(matches_expected);
}

#[tokio::test]
async fn snapshot_ssh_requires_trust_and_matches_both_versions() -> Result<(), ReadError> {
    for (fake, version) in [(Fake::routeros(), "6.49.18"), (Fake::routeros_v7(), "7.20")] {
        let (address, pin) = fake.serve("SSH-2.0-ROSSSH").await;
        let saved = expected("chr:FixtureSSH");
        let mut unapproved = target(address, pin, &saved);
        unapproved.approved_pin = None;
        assert!(
            snapshot(Transport::Ssh, unapproved, &fixture(), version)
                .await
                .is_err()
        );
        assert!(
            snapshot(
                Transport::Ssh,
                target(address, [0; 32], &saved),
                &fixture(),
                version
            )
            .await
            .is_err()
        );
        for invalid in [
            ExpectedIdentity {
                role: Role::Cpe,
                ..expected("chr:FixtureSSH")
            },
            ExpectedIdentity {
                model: "unknown".into(),
                ..expected("chr:FixtureSSH")
            },
            ExpectedIdentity {
                verified_serial: None,
                ..expected("chr:FixtureSSH")
            },
            expected("chr:"),
        ] {
            assert!(
                snapshot(
                    Transport::Ssh,
                    target(address, pin, &invalid),
                    &fixture(),
                    version
                )
                .await
                .is_err()
            );
        }
        assert_eq!(fake.logins.load(Ordering::Relaxed), 0);
        assert!(matches!(
            snapshot(
                Transport::Ssh,
                target(address, pin, &expected("chr:Other")),
                &fixture(),
                version
            )
            .await,
            Err(ReadError::IdentityMismatch)
        ));
        assert!(matches!(
            snapshot(
                Transport::Ssh,
                target(address, pin, &saved),
                &fixture(),
                "7.19"
            )
            .await,
            Err(ReadError::IdentityMismatch)
        ));
        assert_eq!(fake.settings.load(Ordering::Relaxed), 0);
        let (identity, data) = snapshot(
            Transport::Ssh,
            target(address, pin, &saved),
            &fixture(),
            version,
        )
        .await?;
        assert_eq!(identity.role, Role::Router);
        check(data);
        assert_eq!(fake.settings.load(Ordering::Relaxed), 3);
    }
    Ok(())
}

#[tokio::test]
async fn snapshot_https_limits_properties_and_verifies_identity() {
    let mut fake = Command::new("python3")
        .args([
            "-B",
            "-m",
            "acceptance.fakes.mikrotik",
            "--check-projection",
        ])
        .current_dir(concat!(env!("CARGO_MANIFEST_DIR"), "/.."))
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let port = BufReader::new(fake.stdout.take().unwrap())
        .lines()
        .next()
        .unwrap()
        .unwrap()
        .parse::<u16>()
        .unwrap();
    let address = SocketAddr::from(([127, 0, 0, 1], port));
    let pin = tls::capture(address, Instant::now() + Duration::from_secs(5))
        .await
        .unwrap();
    let saved = expected("chr:Fixture01");
    assert!(matches!(
        snapshot(
            Transport::Tls,
            target(address, [0; 32], &saved),
            &fixture(),
            "7.20"
        )
        .await,
        Err(ReadError::CertificateChanged)
    ));
    assert!(matches!(
        snapshot(
            Transport::Tls,
            target(address, pin, &expected("chr:Other")),
            &fixture(),
            "7.20"
        )
        .await,
        Err(ReadError::IdentityMismatch)
    ));
    for version in ["6.49.18", "7.19"] {
        assert!(matches!(
            snapshot(
                Transport::Tls,
                target(address, pin, &saved),
                &fixture(),
                version
            )
            .await,
            Err(ReadError::IdentityMismatch)
        ));
    }
    let (identity, data) = snapshot(
        Transport::Tls,
        target(address, pin, &saved),
        &fixture(),
        "7.20",
    )
    .await
    .unwrap();
    assert_eq!(identity.firmware, "7.20");
    check(data);
    drop(fake.stdin.take());
    assert!(fake.wait().unwrap().success());
}

#[test]
fn snapshot_rejects_malformed_cli_or_unsafe_locations() {
    for body in [
        "",
        "truncated",
        "one\ntwo\n",
        "one\r\ntwo\r\n",
        "nul\0byte\n",
        "\n",
    ] {
        assert!(line(body).is_err());
    }
    for location in [
        "Unassigned",
        "   ",
        "---",
        "unknown",
        "Lab\nEast",
        "Lab;run",
        "$x",
        "/system",
        ":put text",
        "a=b",
        "\0",
        "[redacted]",
    ] {
        assert!(export("true", location, "no").is_err());
    }
    assert!(export("true", &"a".repeat(121), "false").is_err());
    for value in ["", "YES", "1", "enabled", "null", "true\n"] {
        assert!(export(value, "Lab West", "false").is_err());
        assert!(export("true", "Lab West", value).is_err());
    }
    check(export("yes", "  Lab West  ", "true").unwrap());
}

#[test]
fn snapshot_rejects_unexpected_or_incomplete_rest_shapes() {
    for raw in [
        r#"["true","Lab West"]"#,
        r#"{"enabled":"true"}"#,
        r#"{"enabled":true,"location":"Lab West"}"#,
        r#"{"enabled":"yes","location":"Lab","location":"Other"}"#,
        r#"{"enabled":"true","location":"Lab","community":"fixture"}"#,
        r#"{"enabled":"true","location":"Lab","script":"fixture"}"#,
        r#"[{"enabled":"true","location":"Lab"}]"#,
    ] {
        assert!(object::<Snmp>(raw.as_bytes()).is_err());
    }
    for raw in [
        r#"["true"]"#,
        "{}",
        r#"{"ip-forward":"true","ip-forward":"false"}"#,
        r#"{"ip-forward":"true","unexpected":1}"#,
        r#"{"ip-forward":1}"#,
    ] {
        assert!(object::<Ip>(raw.as_bytes()).is_err());
    }
}
