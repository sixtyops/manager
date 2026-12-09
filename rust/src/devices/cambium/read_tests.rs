use std::io::{BufRead, BufReader};
use std::process::{Child, ChildStdout, Command, Stdio};

use crate::read_contract::{ExpectedIdentity, Fingerprint};

use super::*;

const SERIAL: &str = "fixture-serial";
const VERIFIED_TRAFFIC: &[&str] = &["sku", "login", "get_param", "config_export", "logout"];

struct Fake {
    child: Child,
    stdout: BufReader<ChildStdout>,
    address: std::net::SocketAddr,
}

impl Fake {
    fn start(role: &str, fault: &str) -> Self {
        let mut child = Command::new("python3")
            .args([
                "-m",
                "rust.src.devices.cambium.fake_epmp_reader",
                role,
                fault,
            ])
            .current_dir(concat!(env!("CARGO_MANIFEST_DIR"), "/.."))
            .env("PYTHONDONTWRITEBYTECODE", "1")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .expect("start local T2 fake");
        let mut stdout = BufReader::new(child.stdout.take().expect("fake stdout"));
        let mut address = String::new();
        stdout.read_line(&mut address).expect("read fake address");
        Self {
            child,
            stdout,
            address: address.trim().parse().expect("parse fake address"),
        }
    }

    async fn poll(
        &self,
        expected: &ExpectedIdentity,
        pin: Option<Fingerprint>,
    ) -> Result<Poll, PollError> {
        self.poll_with_budget(expected, pin, Duration::from_secs(3))
            .await
    }

    async fn poll_with_budget(
        &self,
        expected: &ExpectedIdentity,
        pin: Option<Fingerprint>,
        budget: Duration,
    ) -> Result<Poll, PollError> {
        let credential = Credential {
            username: "fixture",
            password: "fixture",
        };
        let target = Target {
            address: self.address,
            approved_pin: pin,
            expected,
            deadline: Instant::now() + budget,
        };
        poll(target, &credential).await
    }

    async fn discover(&self, expected: &ExpectedIdentity) -> Fingerprint {
        let discovered = self.poll(expected, None).await.expect("discover pin");
        assert!(discovered.native_export.is_none());
        let ReadOutcome::TrustPending(pin) = discovered.outcome else {
            unreachable!("discovery must precede authentication");
        };
        pin
    }

    fn assert_traffic(mut self, expected: &[&str]) {
        drop(self.child.stdin.take());
        let mut traffic = String::new();
        self.stdout
            .read_line(&mut traffic)
            .expect("read fake traffic");
        assert!(self.child.wait().expect("stop fake").success());
        assert_eq!(
            serde_json::from_str::<Vec<String>>(&traffic).expect("parse fake traffic"),
            expected
        );
    }
}

#[tokio::test]
async fn logs_out_after_a_read_timeout() {
    let expected = registered(Role::Cpe);
    let fake = Fake::start("SM", "slow_export");
    let pin = fake.discover(&expected).await;
    let result = fake
        .poll_with_budget(&expected, Some(pin), Duration::from_millis(800))
        .await;
    assert!(matches!(result, Err(PollError::Read(ReadError::Deadline))));
    fake.assert_traffic(VERIFIED_TRAFFIC);
}

impl Drop for Fake {
    fn drop(&mut self) {
        if matches!(self.child.try_wait(), Ok(None)) {
            let _ = self.child.kill();
            let _ = self.child.wait();
        }
    }
}

fn registered(role: Role) -> ExpectedIdentity {
    let model = match role {
        Role::Ap => "ePMP 4600",
        Role::Cpe => "ePMP 4616",
    };
    ExpectedIdentity {
        model: model.to_owned(),
        verified_serial: None,
        role,
    }
}

#[tokio::test]
async fn test_epmp_poll_and_native_backup() {
    for (role, t2_role, fault, mode, ptp) in [
        (Role::Ap, "AP", "", "1", "0"),
        (Role::Cpe, "SM", "", "2", "1"),
        (Role::Cpe, "SM", "redirect_login", "2", "1"),
    ] {
        let fake = Fake::start(t2_role, fault);
        let expected = registered(role);
        let pin = fake.discover(&expected).await;
        let result = fake
            .poll(&expected, Some(pin))
            .await
            .expect("poll verified device");
        let ReadOutcome::Verified {
            identity,
            observed_at,
        } = result.outcome
        else {
            unreachable!("approved pin must allow poll");
        };
        assert_eq!(identity.model, expected.model);
        assert!(identity.role == role);
        assert_eq!(identity.serial, SERIAL);
        assert_eq!(identity.firmware, "5.11.0");
        assert!(observed_at <= Timestamp::now());
        let export = result.native_export.expect("native export");
        let expected = include_str!("native_export.json")
            .replace("AP_OR_SM", mode)
            .replace("PTP_MODE", ptp);
        assert_eq!(export.as_slice(), expected.as_bytes());
        fake.assert_traffic(VERIFIED_TRAFFIC);
    }
}

#[tokio::test]
async fn rejects_wrong_identity_before_export() {
    for fault in [
        "model",
        "serial",
        "role",
        "missing_serial",
        "firmware_mismatch",
    ] {
        let fake = Fake::start("SM", fault);
        let mut expected = registered(Role::Cpe);
        match fault {
            "model" => expected.model = "ePMP 4600".to_owned(),
            "serial" => expected.verified_serial = Some("other-serial".to_owned()),
            "role" => expected.role = Role::Ap,
            _ => {}
        }
        let pin = fake.discover(&expected).await;
        assert!(
            matches!(
                fake.poll(&expected, Some(pin)).await,
                Err(PollError::Read(ReadError::IdentityMismatch))
            ),
            "{fault}"
        );
        fake.assert_traffic(if fault == "model" {
            &["sku"]
        } else {
            &["sku", "login", "get_param", "logout"]
        });
    }
}

#[tokio::test]
async fn stops_after_authentication_refusal() {
    let expected = registered(Role::Cpe);
    for (fault, error) in [
        ("locked", "account_locked"),
        ("max_users", "session_limit"),
        ("forced_change", "password_change_required"),
        ("html_login", "authentication_failed"),
        ("missing_cookie", "authentication_failed"),
        ("offsite_redirect", "redirect"),
    ] {
        let fake = Fake::start("SM", fault);
        let pin = fake.discover(&expected).await;
        let actual = fake
            .poll(&expected, Some(pin))
            .await
            .err()
            .expect("login refused");
        assert_eq!(actual.to_string(), error, "{fault}");
        match actual {
            PollError::AccountLocked { retry_after } => assert_eq!(retry_after.as_secs(), 180),
            PollError::SessionLimit { retry_after } => assert_eq!(retry_after.as_secs(), 60),
            _ => {}
        }
        fake.assert_traffic(if fault == "forced_change" {
            &["sku", "login", "logout"]
        } else {
            &["sku", "login"]
        });
    }
}

#[tokio::test]
async fn restarts_read_only_once_after_expiry() {
    let expected = registered(Role::Cpe);
    for (fault, should_succeed) in [("expiry_once", true), ("expiry_twice", false)] {
        let fake = Fake::start("SM", fault);
        let pin = fake.discover(&expected).await;
        let result = fake.poll(&expected, Some(pin)).await;
        let mut traffic = vec![
            "sku",
            "login",
            "get_param",
            "config_export",
            "logout",
            "login",
            "get_param",
            "config_export",
        ];
        traffic.push("logout");
        if should_succeed {
            assert!(result.is_ok());
        } else {
            assert!(matches!(
                result,
                Err(PollError::Read(ReadError::SessionExpired))
            ));
        }
        fake.assert_traffic(&traffic);
    }
}

#[tokio::test]
async fn discards_invalid_exports_and_releases_the_session() {
    let expected = registered(Role::Cpe);
    for (fault, error) in [
        ("empty_export", "invalid_response"),
        ("malformed_export", "invalid_response"),
        ("partial_export", "incomplete_native_export"),
        ("missing_export_field", "incomplete_native_export"),
        ("oversized_export", "response_too_large"),
        ("logout_failed", "invalid_response"),
    ] {
        let fake = Fake::start("SM", fault);
        let pin = fake.discover(&expected).await;
        let actual = fake
            .poll(&expected, Some(pin))
            .await
            .err()
            .expect("read fails");
        assert_eq!(actual.to_string(), error, "{fault}");
        fake.assert_traffic(VERIFIED_TRAFFIC);
    }
}

#[tokio::test]
async fn refuses_a_changed_pin_before_sending_http() {
    let expected = registered(Role::Cpe);
    let fake = Fake::start("SM", "");
    let mut pin = fake.discover(&expected).await;
    pin[0] ^= 1;
    assert!(matches!(
        fake.poll(&expected, Some(pin)).await,
        Err(PollError::Read(ReadError::CertificateChanged))
    ));
    fake.assert_traffic(&[]);
}
