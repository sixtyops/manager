use std::{fmt::Write, sync::atomic::Ordering};

use serde_json::json;
use tokio::{io::AsyncWriteExt, net::unix::pipe};

use super::{MAX_INPUT, Request, execute, read_pipe};
use crate::ssh::tests::Fake;

fn input() -> serde_json::Value {
    json!({
        "transport": "ssh",
        "port": 22022,
        "approved_fingerprint": "ab".repeat(32),
        "expected_system_id": "FixtureSSH",
        "expected_firmware": "6.49.18",
        "expected_location": "Lab West",
        "username": "u".repeat(6),
        "password": "x".repeat(12)
    })
}

async fn parse(bytes: &[u8]) -> Option<Request> {
    let (mut tx, rx) = pipe::pipe().unwrap();
    let (sent, result) = tokio::join!(async move { tx.write_all(bytes).await }, read_pipe(rx));
    sent.unwrap();
    result
}

#[tokio::test]
async fn dry_run_only_accepts_a_single_flag() {
    let args = |values: &[&str]| {
        values
            .iter()
            .map(|arg| std::ffi::OsString::from(*arg))
            .collect::<Vec<_>>()
            .into_iter()
    };
    assert_eq!(
        execute(args(&["--dry-run"])).await,
        Some("CHR dry run: PASS")
    );
    assert!(execute(args(&["--dry-run", "extra"])).await.is_none());
    assert!(execute(args(&["--host"])).await.is_none());
}

#[tokio::test]
async fn input_requires_one_bounded_object_without_target_override() {
    let mut value = input();
    let mut bytes = value.to_string().into_bytes();
    assert!(parse(&bytes).await.is_some());
    let positional = json!([
        "ssh",
        22022,
        "ab".repeat(32),
        "FixtureSSH",
        "6.49.18",
        "Lab West",
        "u".repeat(6),
        "x".repeat(12)
    ]);
    assert!(parse(positional.to_string().as_bytes()).await.is_none());
    bytes.resize(MAX_INPUT + 1, b' ');
    assert!(parse(&bytes).await.is_none());
    assert!(parse(&[]).await.is_none());
    assert!(parse(b"{").await.is_none());
    assert!(parse(b"{}").await.is_none());
    assert!(parse(format!("{value}{value}").as_bytes()).await.is_none());
    assert!(
        parse(format!(r#"{{"port":22022,{}"#, &value.to_string()[1..]).as_bytes())
            .await
            .is_none()
    );
    value["ip"] = json!("192.0.2.1");
    assert!(parse(value.to_string().as_bytes()).await.is_none());
}

#[tokio::test]
async fn regular_file_is_rejected_as_input() {
    let input = tempfile::tempfile().unwrap();
    assert!(pipe::Receiver::from_owned_fd(input.into()).is_err());
}

#[test]
fn invalid_targets_are_refused_before_connect() {
    for (field, invalid) in [
        ("port", json!(443)),
        ("transport", json!("tls")),
        ("approved_fingerprint", json!("ab".repeat(31))),
        ("approved_fingerprint", json!("λ".repeat(32))),
        ("expected_system_id", json!("---")),
        ("expected_firmware", json!("7.+1")),
        ("expected_location", json!("  ")),
        ("expected_location", json!("unknown")),
        ("expected_location", json!("a".repeat(121))),
        ("username", json!("")),
        ("password", json!("")),
    ] {
        let mut value = input();
        value[field] = invalid;
        let request: Request = serde_json::from_value(value).unwrap();
        assert!(request.pin().is_none());
    }
}

#[tokio::test]
async fn require_both_pinned_reads_and_stop_on_the_first_mismatch() {
    let fake = Fake::routeros();
    let (address, pin) = fake.serve("SSH-2.0-ROSSSH").await;
    let mut request: Request = serde_json::from_value(input()).unwrap();
    request.port = address.port();
    assert!(request.verify().await.is_none());
    assert_eq!(fake.logins.load(Ordering::Relaxed), 0);

    request.approved_fingerprint.clear();
    for byte in pin {
        write!(request.approved_fingerprint, "{byte:02x}").unwrap();
    }
    assert!(request.verify().await.is_some());
    assert_eq!(fake.logins.load(Ordering::Relaxed), 2);
    request.expected_location = "Different site".into();
    assert!(request.verify().await.is_none());
    assert_eq!(fake.logins.load(Ordering::Relaxed), 3);
    request.expected_location = "Lab West".into();
    let settings = fake.settings.load(Ordering::Relaxed);
    request.expected_firmware = "7.20".into();
    assert!(request.verify().await.is_none());
    assert_eq!(fake.logins.load(Ordering::Relaxed), 4);
    assert_eq!(fake.settings.load(Ordering::Relaxed), settings);
}

#[tokio::test]
async fn reject_changed_forwarding_on_the_second_read() {
    let mut fake = Fake::routeros();
    fake.change_forwarding = true;
    let (address, pin) = fake.serve("SSH-2.0-ROSSSH").await;
    let mut request: Request = serde_json::from_value(input()).unwrap();
    request.port = address.port();
    request.approved_fingerprint.clear();
    for byte in pin {
        write!(request.approved_fingerprint, "{byte:02x}").unwrap();
    }
    assert!(request.verify().await.is_none());
    assert_eq!(fake.logins.load(Ordering::Relaxed), 2);
    assert_eq!(fake.settings.load(Ordering::Relaxed), 6);
}
