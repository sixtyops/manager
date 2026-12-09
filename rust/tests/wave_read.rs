//! Exercise the Wave reader against the loopback T2 fake.

#![allow(clippy::expect_used, clippy::unwrap_used)]

#[path = "../src/devices/read_contract/mod.rs"]
#[expect(dead_code, reason = "The Tachyon outcome belongs to its probe.")]
mod read_contract;
#[path = "../src/devices/ubiquiti/read.rs"]
mod wave;

use std::fs;
use std::io::{BufRead, BufReader, ErrorKind};
use std::net::SocketAddr;
use std::process::{Child, Command, Stdio};
use std::time::Duration;

use read_contract::{Credential, ExpectedIdentity, Fingerprint, Role, Target};
use tempfile::{TempDir, tempdir};
use tokio::time::Instant;
use wave::{WaveReadError, WaveReadOutcome, poll};

const PUBLIC: &str = "GET /api/v1.0/public/device";
const LOGIN: &str = "POST /api/v1.0/user/login";
const DEVICE: &str = "GET /api/v1.0/device";
const EXPORT: &str = "GET /api/v1.0/system/airos/configuration";
const LOGOUT: &str = "POST /api/v1.0/user/logout";

struct Fake {
    child: Child,
    data: TempDir,
    address: SocketAddr,
    pin: Fingerprint,
}

impl Fake {
    fn start(mode: &str) -> Self {
        let data = tempdir().unwrap();
        let mut child = Command::new("python3")
            .arg(concat!(
                env!("CARGO_MANIFEST_DIR"),
                "/src/devices/ubiquiti/fixtures/serve_wave.py"
            ))
            .arg(mode)
            .arg(data.path())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        let mut ready = String::new();
        BufReader::new(child.stdout.take().unwrap())
            .read_line(&mut ready)
            .unwrap();
        let (address, pin) = serde_json::from_str(&ready).expect("Wave fake failed to start");
        Self {
            child,
            data,
            address,
            pin,
        }
    }

    async fn poll(
        &self,
        expected: &ExpectedIdentity,
        approved_pin: Option<Fingerprint>,
        budget_ms: u64,
    ) -> Result<WaveReadOutcome, WaveReadError> {
        poll(
            Target {
                address: self.address,
                approved_pin,
                expected,
                deadline: Instant::now() + Duration::from_millis(budget_ms),
            },
            &Credential {
                username: "admin",
                password: "fake",
            },
        )
        .await
    }

    fn check_traffic(&self, expected: &[&str]) {
        let traffic =
            fs::read_to_string(self.data.path().join("traffic")).unwrap_or_else(|error| {
                assert_eq!(error.kind(), ErrorKind::NotFound);
                String::new()
            });
        assert_eq!(traffic.lines().collect::<Vec<_>>(), expected);
    }
}

impl Drop for Fake {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

fn expected(model: &str, role: Role, serial: Option<&str>) -> ExpectedIdentity {
    ExpectedIdentity {
        model: model.into(),
        role,
        verified_serial: serial.map(str::to_owned),
    }
}

#[tokio::test]
async fn wave_reads_ap_and_cpe_and_returns_raw_export() {
    for (mode, model, role) in [
        ("ap", "Wave-AP", Role::Ap),
        ("normal", "Wave-Nano", Role::Cpe),
    ] {
        let fake = Fake::start(mode);
        let result = fake
            .poll(&expected(model, role, None), Some(fake.pin), 2000)
            .await
            .unwrap();
        let WaveReadOutcome::Verified {
            identity,
            observed_at,
            native_export,
        } = result
        else {
            unreachable!("approved fake certificate must allow the poll");
        };
        assert_eq!(identity.model, model);
        assert_eq!(identity.serial, "FIXTURE-SERIAL");
        assert!(identity.role == role);
        assert_eq!(identity.firmware, "2.3.4");
        assert!(observed_at <= jiff::Timestamp::now());
        if mode == "ap" {
            assert_eq!(
                native_export,
                include_bytes!("../src/devices/ubiquiti/fixtures/ap-export.json")
            );
        } else {
            assert_eq!(
                native_export,
                br#"{"system": {"hostname": "fake-wave"}, "wireless": {"interfaces": [{"apMode": false, "ptpMode": false}]}}"#
            );
        }
        fake.check_traffic(&[PUBLIC, LOGIN, DEVICE, EXPORT, LOGOUT]);
    }
}

#[tokio::test]
async fn wave_checks_tls_before_http_and_family_before_login() {
    let identity = expected("Wave-Nano", Role::Cpe, None);
    let fake = Fake::start("wrong_family");
    assert!(matches!(
        fake.poll(&identity, None, 2000).await.unwrap(),
        WaveReadOutcome::TrustPending(pin) if pin == fake.pin
    ));
    let mut wrong_pin = fake.pin;
    wrong_pin[0] ^= 1;
    assert_error(
        fake.poll(&identity, Some(wrong_pin), 2000).await,
        "certificate_changed",
    );
    fake.check_traffic(&[]);
    assert_error(
        fake.poll(&identity, Some(fake.pin), 2000).await,
        "identity_mismatch",
    );
    fake.check_traffic(&[PUBLIC]);
}

#[tokio::test]
async fn wave_rechecks_identity_and_export_before_returning_data() {
    let identity_failure = &[PUBLIC, LOGIN, DEVICE, LOGOUT][..];
    let export_read = &[PUBLIC, LOGIN, DEVICE, EXPORT, LOGOUT][..];
    for (mode, role, serial, error, traffic) in [
        (
            "normal",
            Role::Cpe,
            "WRONG",
            "identity_mismatch",
            identity_failure,
        ),
        (
            "changed_model",
            Role::Cpe,
            "FIXTURE-SERIAL",
            "identity_mismatch",
            identity_failure,
        ),
        (
            "bad_firmware",
            Role::Cpe,
            "FIXTURE-SERIAL",
            "identity_mismatch",
            identity_failure,
        ),
        (
            "normal",
            Role::Ap,
            "FIXTURE-SERIAL",
            "identity_mismatch",
            export_read,
        ),
    ] {
        let fake = Fake::start(mode);
        let expected = expected("Wave-Nano", role, Some(serial));
        assert_error(fake.poll(&expected, Some(fake.pin), 2000).await, error);
        fake.check_traffic(traffic);
    }

    let identity = expected("Wave-Nano", Role::Cpe, Some("FIXTURE-SERIAL"));
    for (mode, error) in [
        ("empty", "invalid_response"),
        ("malformed", "invalid_response"),
        ("html_export", "invalid_response"),
        ("incomplete", "invalid_response"),
        ("ptp", "invalid_response"),
        ("oversized", "response_too_large"),
        ("logout_failed", "logout_failed"),
        ("logout_html", "logout_failed"),
    ] {
        let fake = Fake::start(mode);
        assert_error(fake.poll(&identity, Some(fake.pin), 2000).await, error);
        fake.check_traffic(export_read);
    }
}

#[tokio::test]
async fn wave_only_retries_an_expired_authenticated_session() {
    let expected = expected("Wave-Nano", Role::Cpe, Some("FIXTURE-SERIAL"));
    let fake = Fake::start("stale");
    let outcome = fake.poll(&expected, Some(fake.pin), 2000).await.unwrap();
    assert!(
        matches!(outcome, WaveReadOutcome::Verified { identity, .. } if identity.firmware == "2.4.0")
    );
    fake.check_traffic(&[
        PUBLIC, LOGIN, DEVICE, EXPORT, LOGOUT, LOGIN, DEVICE, EXPORT, LOGOUT,
    ]);

    for (mode, error, budget, traffic) in [
        (
            "always_expired",
            "session_expired",
            2000,
            &[PUBLIC, LOGIN, DEVICE, LOGOUT, LOGIN, DEVICE, LOGOUT][..],
        ),
        (
            "expired_logout_failed",
            "logout_failed",
            2000,
            &[PUBLIC, LOGIN, DEVICE, EXPORT, LOGOUT],
        ),
        ("locked", "account_locked", 2000, &[PUBLIC, LOGIN]),
        ("limited", "login_limited", 2000, &[PUBLIC, LOGIN]),
        (
            "html_login",
            "authentication_failed",
            2000,
            &[PUBLIC, LOGIN],
        ),
        (
            "change_password",
            "password_change_required",
            2000,
            &[PUBLIC, LOGIN, LOGOUT],
        ),
        ("slow_login", "deadline", 240, &[PUBLIC, LOGIN]),
        (
            "slow_export",
            "deadline",
            400,
            &[PUBLIC, LOGIN, DEVICE, EXPORT, LOGOUT],
        ),
    ] {
        let fake = Fake::start(mode);
        assert_error(fake.poll(&expected, Some(fake.pin), budget).await, error);
        fake.check_traffic(traffic);
    }
}

fn assert_error(result: Result<WaveReadOutcome, WaveReadError>, expected: &str) {
    assert_eq!(
        result.err().map(|error| error.to_string()).as_deref(),
        Some(expected)
    );
}
