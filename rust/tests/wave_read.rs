//! Exercise the Wave reader against the loopback T2 fake.

#![allow(clippy::expect_used, clippy::unwrap_used)]

#[path = "../src/devices/read_contract/mod.rs"]
#[expect(dead_code, reason = "The Tachyon outcome belongs to its probe.")]
mod read_contract;
use sixtyops_manager::ubiquiti as wave;

use std::fs;
use std::io::ErrorKind;
use std::net::SocketAddr;
use std::process::{Child, Command, Stdio};
use std::time::Duration;

use reqwest::StatusCode;
use sixtyops_manager::read_contract::{Credential, ExpectedIdentity, Fingerprint, Role, Target};
use tempfile::{TempDir, tempdir};
use tokio::time::Instant;
use wave::{WaveReadError, WaveReadOutcome, poll};

const PUBLIC: &str = "GET /api/v1.0/public/device";
const LOGIN: &str = "POST /api/v1.0/user/login";
const DEVICE: &str = "GET /api/v1.0/device";
const EXPORT: &str = "GET /api/v1.0/system/airos/configuration";
const LOGOUT: &str = "POST /api/v1.0/user/logout";
const STATISTICS: &str = "GET /api/v1.0/statistics";
const INTERFACES: &str = "GET /api/v1.0/interfaces";

struct Fake {
    _child: FakeChild,
    data: TempDir,
    address: SocketAddr,
    pin: Fingerprint,
}

struct FakeChild(Child);

impl Drop for FakeChild {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

impl Fake {
    async fn start(mode: &str) -> Self {
        let data = tempdir().unwrap();
        let mut child = FakeChild(
            Command::new("python3")
                .arg(concat!(
                    env!("CARGO_MANIFEST_DIR"),
                    "/src/devices/ubiquiti/fixtures/serve_wave.py"
                ))
                .arg(mode)
                .arg(data.path())
                .stdin(Stdio::null())
                .spawn()
                .unwrap(),
        );
        let ready_path = data.path().join("ready");
        let deadline = Instant::now() + Duration::from_secs(12);
        let ready = loop {
            assert!(Instant::now() < deadline, "Wave fake readiness timed out");
            match fs::read(&ready_path) {
                Ok(ready) => break ready,
                Err(error) => assert_eq!(error.kind(), ErrorKind::NotFound),
            }
            assert!(
                child.0.try_wait().unwrap().is_none(),
                "Wave fake exited before readiness"
            );
            tokio::time::sleep(Duration::from_millis(10)).await;
        };
        let (address, pin) = serde_json::from_slice(&ready).expect("Invalid Wave fake readiness");
        Self {
            _child: child,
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

fn expected(model: &str, role: Role, serial: Option<&str>) -> ExpectedIdentity {
    ExpectedIdentity {
        model: model.into(),
        role,
        verified_serial: serial.map(str::to_owned),
    }
}

#[tokio::test]
async fn wave_reads_ap_and_cpe_and_returns_raw_export() {
    for (mode, model, role, fixture) in [
        (
            "ap",
            "Wave-AP",
            Role::Ap,
            &include_bytes!("../src/devices/ubiquiti/fixtures/ap-export.json")[..],
        ),
        (
            "logout_json_success",
            "Wave-Nano",
            Role::Cpe,
            &include_bytes!("../src/devices/ubiquiti/fixtures/cpe-export.json")[..],
        ),
    ] {
        let fake = Fake::start(mode).await;
        let result = fake
            .poll(&expected(model, role, None), Some(fake.pin), 2000)
            .await
            .unwrap();
        let WaveReadOutcome::Verified {
            identity,
            observed_at,
            platform,
            native_export,
        } = result
        else {
            unreachable!("approved fake certificate must allow the poll");
        };
        assert_eq!(
            platform,
            if role == Role::Ap {
                Some("MGMP.ipq807x")
            } else {
                None
            }
        );
        assert_eq!(identity.model, model);
        assert_eq!(identity.serial, "FIXTURE-SERIAL");
        assert_eq!(identity.role, role);
        assert_eq!(identity.firmware, "2.3.4");
        assert!(observed_at <= jiff::Timestamp::now());
        assert_eq!(native_export, fixture);
        if role == Role::Ap {
            fake.check_traffic(&[
                PUBLIC, LOGIN, DEVICE, EXPORT, STATISTICS, INTERFACES, LOGOUT,
            ]);
        } else {
            fake.check_traffic(&[PUBLIC, LOGIN, DEVICE, EXPORT, LOGOUT]);
        }
    }
}

#[tokio::test]
async fn wave_checks_tls_before_http_and_family_before_login() {
    let identity = expected("Wave-Nano", Role::Cpe, None);
    let fake = Fake::start("wrong_family").await;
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
        let fake = Fake::start(mode).await;
        let expected = expected("Wave-Nano", role, Some(serial));
        assert_error(fake.poll(&expected, Some(fake.pin), 2000).await, error);
        fake.check_traffic(traffic);
    }

    let identity = expected("Wave-Nano", Role::Cpe, Some("FIXTURE-SERIAL"));
    for (mode, error) in [
        ("empty", "invalid_response"),
        ("malformed", "invalid_response"),
        ("html_export", "invalid_response"),
        ("ptp", "invalid_response"),
        ("oversized", "response_too_large"),
        ("logout_failed", "logout_failed"),
        ("logout_html", "logout_failed"),
        ("logout_empty_object", "logout_failed"),
    ] {
        let fake = Fake::start(mode).await;
        assert_error(fake.poll(&identity, Some(fake.pin), 2000).await, error);
        fake.check_traffic(export_read);
    }
}

#[tokio::test]
async fn wave_reads_export_without_services() {
    // Real Wave firmware exports {network, system, wireless} with no `services`.
    for (mode, model, role) in [
        ("ap_without_services", "Wave-AP", Role::Ap),
        ("cpe_without_services", "Wave-Nano", Role::Cpe),
    ] {
        let fake = Fake::start(mode).await;
        let result = fake
            .poll(
                &expected(model, role, Some("FIXTURE-SERIAL")),
                Some(fake.pin),
                2000,
            )
            .await
            .unwrap();
        let WaveReadOutcome::Verified {
            identity,
            native_export,
            ..
        } = result
        else {
            unreachable!("export without services must verify");
        };
        assert_eq!(identity.role, role);
        let parsed: serde_json::Value = serde_json::from_slice(&native_export).unwrap();
        assert!(parsed.get("services").is_none());
        for section in ["network", "system", "wireless"] {
            assert!(parsed.get(section).is_some(), "missing {section}");
        }
        if role == Role::Ap {
            fake.check_traffic(&[
                PUBLIC, LOGIN, DEVICE, EXPORT, STATISTICS, INTERFACES, LOGOUT,
            ]);
        } else {
            fake.check_traffic(&[PUBLIC, LOGIN, DEVICE, EXPORT, LOGOUT]);
        }
    }
}

#[tokio::test]
async fn wave_dual_radio_reads_enabled_ap_and_ignores_disabled_ptp() {
    let fake = Fake::start("dual_radio").await;
    let result = fake
        .poll(
            &expected("Wave-AP", Role::Ap, Some("FIXTURE-SERIAL")),
            Some(fake.pin),
            2000,
        )
        .await
        .unwrap();
    assert!(
        matches!(result, WaveReadOutcome::Verified { identity, .. } if identity.role == Role::Ap)
    );
    fake.check_traffic(&[
        PUBLIC, LOGIN, DEVICE, EXPORT, STATISTICS, INTERFACES, LOGOUT,
    ]);
}

#[tokio::test]
async fn wave_rejects_disabled_and_conflicting_enabled_interfaces() {
    // All-disabled, enabled apMode conflict, and enabled ptpMode all fail closed.
    // (`ptp` is the CPE export with its sole interface set to ptpMode.)
    for (mode, model, role) in [
        ("all_disabled", "Wave-AP", Role::Ap),
        ("ap_conflict", "Wave-AP", Role::Ap),
        ("ptp", "Wave-Nano", Role::Cpe),
    ] {
        let fake = Fake::start(mode).await;
        assert_error(
            fake.poll(
                &expected(model, role, Some("FIXTURE-SERIAL")),
                Some(fake.pin),
                2000,
            )
            .await,
            "invalid_response",
        );
        fake.check_traffic(&[PUBLIC, LOGIN, DEVICE, EXPORT, LOGOUT]);
    }
}

#[tokio::test]
async fn wave_requires_each_export_section_for_both_roles() {
    for (name, model, role) in [("ap", "Wave-AP", Role::Ap), ("cpe", "Wave-Nano", Role::Cpe)] {
        let identity = expected(model, role, Some("FIXTURE-SERIAL"));
        for section in ["system", "wireless", "network"] {
            let fake = Fake::start(&format!("{name}_without_{section}")).await;
            assert_error(
                fake.poll(&identity, Some(fake.pin), 2000).await,
                "invalid_response",
            );
            fake.check_traffic(&[PUBLIC, LOGIN, DEVICE, EXPORT, LOGOUT]);
        }
    }
}

#[tokio::test]
async fn wave_refuses_login_redirect_and_logs_out() {
    let fake = Fake::start("login_redirect").await;
    let identity = expected("Wave-Nano", Role::Cpe, None);
    assert_error(fake.poll(&identity, Some(fake.pin), 2000).await, "redirect");
    fake.check_traffic(&[PUBLIC, LOGIN, LOGOUT]);
}

#[tokio::test]
async fn wave_fake_rejects_a_revoked_token() {
    let fake = Fake::start("normal").await;
    let client = read_contract::tls::client(Some(fake.pin)).unwrap().0;
    let base = format!("https://{}/api/v1.0", fake.address);
    let login = client
        .post(format!("{base}/user/login"))
        .header("content-type", "application/json")
        .body(r#"{"username":"admin","password":"fake"}"#)
        .timeout(Duration::from_secs(2))
        .send()
        .await
        .unwrap();
    let mut token = login.headers().get("x-auth-token").unwrap().clone();
    token.set_sensitive(true);
    let request = |method, path| {
        client
            .request(method, format!("{base}{path}"))
            .header("x-auth-token", token.clone())
            .timeout(Duration::from_secs(2))
    };
    let paths = ["/device", "/system/airos/configuration"];
    for path in paths {
        let response = request(reqwest::Method::GET, path).send().await.unwrap();
        assert_eq!(response.status(), StatusCode::OK);
    }
    let logout = request(reqwest::Method::POST, "/user/logout")
        .body("")
        .send()
        .await
        .unwrap();
    assert_eq!(logout.status(), StatusCode::NO_CONTENT);
    for path in paths {
        let response = request(reqwest::Method::GET, path).send().await.unwrap();
        assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
    }
}

#[tokio::test]
async fn wave_only_retries_an_expired_authenticated_session() {
    let expected = expected("Wave-Nano", Role::Cpe, Some("FIXTURE-SERIAL"));
    let fake = Fake::start("stale").await;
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
        ("slow_login", "deadline", 2000, &[PUBLIC, LOGIN]),
        (
            "slow_export",
            "deadline",
            2000,
            &[PUBLIC, LOGIN, DEVICE, EXPORT, LOGOUT],
        ),
    ] {
        let fake = Fake::start(mode).await;
        assert_error(fake.poll(&expected, Some(fake.pin), budget).await, error);
        fake.check_traffic(traffic);
    }
}

#[tokio::test]
async fn wave_mac_only_device_uses_namespaced_wave_mac_as_serial() {
    let fake = Fake::start("mac_only").await;
    let result = fake
        .poll(
            &expected("Wave-Nano", Role::Cpe, None),
            Some(fake.pin),
            2000,
        )
        .await
        .unwrap();
    assert!(
        matches!(result, WaveReadOutcome::Verified { identity, .. } if identity.serial == "wave-mac:AC:8B:A9:BF:C7:95")
    );
    // Subsequent poll pinned to the stored namespaced identity matches.
    let result = fake
        .poll(
            &expected("Wave-Nano", Role::Cpe, Some("wave-mac:AC:8B:A9:BF:C7:95")),
            Some(fake.pin),
            2000,
        )
        .await
        .unwrap();
    assert!(
        matches!(result, WaveReadOutcome::Verified { identity, .. } if identity.serial == "wave-mac:AC:8B:A9:BF:C7:95")
    );
    fake.check_traffic(&[
        PUBLIC, LOGIN, DEVICE, EXPORT, LOGOUT, PUBLIC, LOGIN, DEVICE, EXPORT, LOGOUT,
    ]);

    // A raw un-namespaced MAC pin fails closed against the namespaced identity.
    let fake = Fake::start("mac_only").await;
    assert_error(
        fake.poll(
            &expected("Wave-Nano", Role::Cpe, Some("AC:8B:A9:BF:C7:95")),
            Some(fake.pin),
            2000,
        )
        .await,
        "identity_mismatch",
    );
    fake.check_traffic(&[PUBLIC, LOGIN, DEVICE, LOGOUT]);

    // A different MAC than the pinned serial rejects.
    let fake = Fake::start("mac_only").await;
    assert_error(
        fake.poll(
            &expected("Wave-Nano", Role::Cpe, Some("wave-mac:AC:8B:A9:BF:C7:96")),
            Some(fake.pin),
            2000,
        )
        .await,
        "identity_mismatch",
    );
    fake.check_traffic(&[PUBLIC, LOGIN, DEVICE, LOGOUT]);
}

#[tokio::test]
async fn wave_mac_only_missing_or_dummy_mac_rejects() {
    for mode in ["mac_missing", "mac_malformed", "mac_zero", "mac_broadcast"] {
        let fake = Fake::start(mode).await;
        assert_error(
            fake.poll(
                &expected("Wave-Nano", Role::Cpe, None),
                Some(fake.pin),
                2000,
            )
            .await,
            "identity_mismatch",
        );
        fake.check_traffic(&[PUBLIC, LOGIN, DEVICE, LOGOUT]);
    }
}

#[tokio::test]
async fn wave_serial_takes_precedence_over_mac() {
    let fake = Fake::start("mac_and_serial").await;
    let result = fake
        .poll(
            &expected("Wave-Nano", Role::Cpe, Some("FIXTURE-SERIAL")),
            Some(fake.pin),
            2000,
        )
        .await
        .unwrap();
    assert!(
        matches!(result, WaveReadOutcome::Verified { identity, .. } if identity.serial == "FIXTURE-SERIAL")
    );
    fake.check_traffic(&[PUBLIC, LOGIN, DEVICE, EXPORT, LOGOUT]);

    let fake = Fake::start("mac_and_serial").await;
    assert_error(
        fake.poll(
            &expected("Wave-Nano", Role::Cpe, Some("AC:8B:A9:BF:C7:95")),
            Some(fake.pin),
            2000,
        )
        .await,
        "identity_mismatch",
    );
    fake.check_traffic(&[PUBLIC, LOGIN, DEVICE, LOGOUT]);
}

#[tokio::test]
async fn wave_ap_peers_from_statistics_populate_identity() {
    let fake = Fake::start("ap_peers_statistics").await;
    let result = fake
        .poll(
            &expected("Wave-AP", Role::Ap, Some("FIXTURE-SERIAL")),
            Some(fake.pin),
            2000,
        )
        .await
        .unwrap();
    let WaveReadOutcome::Verified { identity, .. } = result else {
        unreachable!("AP peers poll must verify");
    };
    let peers = identity.peers.expect("statistics peers must populate");
    assert_eq!(peers.len(), 2);
    assert_eq!(peers[0].mac, "AC:8B:A9:BF:C7:96");
    assert_eq!(peers[0].ipv4.as_deref(), Some("192.0.2.50"));
    assert_eq!(peers[1].mac, "AC:8B:A9:BF:C7:97");
    assert_eq!(peers[1].ipv4.as_deref(), Some("192.0.2.51"));
    fake.check_traffic(&[PUBLIC, LOGIN, DEVICE, EXPORT, STATISTICS, LOGOUT]);
}

#[tokio::test]
async fn wave_ap_micro_reads_peer_identity_and_management_ip_from_statistics() {
    let fake = Fake::start("ap_peers_micro").await;
    let result = fake
        .poll(
            &expected(
                "Wave-AP-Micro",
                Role::Ap,
                Some("wave-mac:AC:8B:A9:BF:C7:95"),
            ),
            Some(fake.pin),
            2000,
        )
        .await
        .unwrap();
    let WaveReadOutcome::Verified { identity, .. } = result else {
        unreachable!("AP poll must verify");
    };
    let peers = identity
        .peers
        .expect("statistics must contain a peer table");
    assert_eq!(peers.len(), 1);
    assert_eq!(peers[0].mac, "AC:8B:A9:BF:C7:98");
    assert_eq!(peers[0].ipv4.as_deref(), Some("192.0.2.52"));
    fake.check_traffic(&[PUBLIC, LOGIN, DEVICE, EXPORT, STATISTICS, LOGOUT]);
}

#[tokio::test]
async fn wave_ap_peers_fall_back_to_interfaces() {
    let fake = Fake::start("ap_peers_interfaces").await;
    let result = fake
        .poll(
            &expected("Wave-AP", Role::Ap, Some("FIXTURE-SERIAL")),
            Some(fake.pin),
            2000,
        )
        .await
        .unwrap();
    let WaveReadOutcome::Verified { identity, .. } = result else {
        unreachable!("AP peers fallback must verify");
    };
    let peers = identity.peers.expect("interfaces peers must populate");
    assert_eq!(peers.len(), 1);
    assert_eq!(peers[0].mac, "AC:8B:A9:BF:C7:98");
    assert_eq!(peers[0].ipv4.as_deref(), Some("192.0.2.52"));
    fake.check_traffic(&[
        PUBLIC, LOGIN, DEVICE, EXPORT, STATISTICS, INTERFACES, LOGOUT,
    ]);
}

#[tokio::test]
async fn wave_ap_without_peer_endpoints_still_verifies() {
    let fake = Fake::start("ap_peers_none").await;
    let result = fake
        .poll(
            &expected("Wave-AP", Role::Ap, Some("FIXTURE-SERIAL")),
            Some(fake.pin),
            2000,
        )
        .await
        .unwrap();
    assert!(matches!(
        result,
        WaveReadOutcome::Verified { identity, .. } if identity.role == Role::Ap && identity.peers.is_none()
    ));
    fake.check_traffic(&[
        PUBLIC, LOGIN, DEVICE, EXPORT, STATISTICS, INTERFACES, LOGOUT,
    ]);
}

#[tokio::test]
async fn wave_cpe_mac_populates_interface_macs() {
    let fake = Fake::start("mac_only").await;
    let result = fake
        .poll(
            &expected("Wave-Nano", Role::Cpe, None),
            Some(fake.pin),
            2000,
        )
        .await
        .unwrap();
    let WaveReadOutcome::Verified { identity, .. } = result else {
        unreachable!("CPE mac poll must verify");
    };
    assert_eq!(identity.interface_macs, vec!["AC:8B:A9:BF:C7:95"]);
    assert!(identity.peers.is_none());
    fake.check_traffic(&[PUBLIC, LOGIN, DEVICE, EXPORT, LOGOUT]);
}

fn assert_error(result: Result<WaveReadOutcome, WaveReadError>, expected: &str) {
    assert_eq!(
        result.err().map(|error| error.to_string()).as_deref(),
        Some(expected)
    );
}
