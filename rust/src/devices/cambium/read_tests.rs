use std::io::{self, BufRead, BufReader};
use std::process::{Child, Command, Stdio};
use std::sync::mpsc::{self, Receiver};
use std::thread;

use crate::read_contract::{ExpectedIdentity, Fingerprint};

use super::*;

const SERIAL: &str = "fixture-serial";
const VERIFIED_TRAFFIC: &[&str] = &["sku", "login", "get_param", "config_export", "logout"];

pub(crate) struct Fake {
    process: FakeProcess,
    lines: Receiver<io::Result<String>>,
    address: std::net::SocketAddr,
}

struct FakeProcess(Child);

impl Drop for FakeProcess {
    fn drop(&mut self) {
        if !matches!(self.0.try_wait(), Ok(Some(_))) && self.0.kill().is_ok() {
            let _ = self.0.wait();
        }
    }
}

impl Fake {
    pub(crate) fn start(role: &str, fault: &str) -> Self {
        let child = Command::new("python3")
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
        let mut process = FakeProcess(child);
        let stdout = process.0.stdout.take().expect("fake stdout");
        let (sender, lines) = mpsc::channel();
        thread::spawn(move || {
            for line in BufReader::new(stdout).lines().take(2) {
                if sender.send(line).is_err() {
                    break;
                }
            }
        });
        let address = lines
            .recv_timeout(Duration::from_secs(15))
            .expect("fake must report its address")
            .expect("read fake address")
            .parse()
            .expect("parse fake address");
        Self {
            process,
            lines,
            address,
        }
    }

    pub(crate) async fn poll(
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

    pub(crate) async fn discover(&self, expected: &ExpectedIdentity) -> Fingerprint {
        let discovered = self.poll(expected, None).await.expect("discover pin");
        assert!(discovered.native_export.is_none());
        let ReadOutcome::TrustPending(pin) = discovered.outcome else {
            unreachable!("discovery must precede authentication");
        };
        pin
    }

    fn assert_traffic(mut self, expected: &[&str]) {
        drop(self.process.0.stdin.take());
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        let traffic = self
            .lines
            .recv_timeout(Duration::from_secs(5))
            .expect("fake must report its traffic")
            .expect("read fake traffic");
        loop {
            if let Some(status) = self.process.0.try_wait().expect("wait for fake exit") {
                assert!(status.success());
                break;
            }
            assert!(std::time::Instant::now() < deadline, "fake must exit");
            thread::sleep(Duration::from_millis(10));
        }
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
        .poll_with_budget(&expected, Some(pin), Duration::from_secs(4))
        .await;
    assert!(matches!(result, Err(PollError::Read(ReadError::Deadline))));
    fake.assert_traffic(VERIFIED_TRAFFIC);
}

#[tokio::test]
async fn logs_out_when_login_body_fails_after_session_headers() {
    let expected = registered(Role::Cpe);
    for fault in ["slow_login_body", "oversized_login_body"] {
        let fake = Fake::start("SM", fault);
        let pin = fake.discover(&expected).await;
        let result = fake
            .poll_with_budget(&expected, Some(pin), Duration::from_secs(4))
            .await;
        assert!(
            matches!(
                (fault, result),
                ("slow_login_body", Err(PollError::Read(ReadError::Deadline)))
                    | (
                        "oversized_login_body",
                        Err(PollError::Read(ReadError::ResponseTooLarge))
                    )
            ),
            "{fault}"
        );
        fake.assert_traffic(&["sku", "login", "logout"]);
    }
}

fn registered(role: Role) -> ExpectedIdentity {
    assert!(
        !matches!(role, Role::Router | Role::Switch),
        "ePMP fixtures cover AP and CPE only"
    );
    ExpectedIdentity {
        model: "ePMP AX".to_owned(),
        verified_serial: None,
        role,
    }
}

#[tokio::test]
async fn reads_epmp_identity_and_returns_native_export() {
    for (role, t2_role, fault, mode, ptp) in [
        (Role::Ap, "AP", "", "1", "0"),
        (Role::Cpe, "SM", "", "2", "1"),
        (Role::Cpe, "SM", "redirect_login", "2", "1"),
        (Role::Cpe, "SM", "false_password_flags", "2", "1"),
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
        assert_eq!(identity.role, role);
        if role == Role::Ap {
            assert_eq!(identity.interface_macs, ["02:aa:00:00:00:10"]);
            let peers = identity.peers.expect("connected SMs");
            assert_eq!(peers.len(), 2);
            assert_eq!(peers[0].mac, "02:aa:00:00:00:01");
            assert_eq!(peers[0].ipv4.as_deref(), Some("192.0.2.10"));
            assert_eq!(peers[0].model.as_deref(), Some("ePMP 4616"));
            assert!(peers[1].ipv4.is_none() && peers[1].model.is_none());
        } else {
            assert_eq!(identity.interface_macs, ["02:aa:00:00:00:01"]);
            assert!(identity.peers.is_none());
        }
        assert_eq!(identity.serial, SERIAL);
        assert_eq!(identity.firmware, "5.11.0");
        assert!(observed_at <= Timestamp::now());
        let export = result.native_export.expect("native export");
        let expected = include_str!("native_export.json")
            .replace("AP_OR_SM", mode)
            .replace("PTP_MODE", ptp);
        assert!(
            export.as_slice() == expected.as_bytes(),
            "the reader must preserve the native export bytes"
        );
        fake.assert_traffic(VERIFIED_TRAFFIC);
    }
}

#[tokio::test]
async fn rejects_wrong_identity_before_export() {
    for fault in [
        "model",
        "serial",
        "role",
        "router",
        "missing_serial",
        "firmware_mismatch",
    ] {
        let fake = Fake::start("SM", fault);
        let mut expected = registered(Role::Cpe);
        match fault {
            "model" => expected.model = "ePMP AC".to_owned(),
            "serial" => expected.verified_serial = Some("other-serial".to_owned()),
            "role" => expected.role = Role::Ap,
            "router" => expected.role = Role::Router,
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
        fake.assert_traffic(match fault {
            "model" => &["sku"],
            "missing_serial" => &["sku", "login", "get_param", "get_param", "logout"],
            _ => &["sku", "login", "get_param", "logout"],
        });
    }
}

#[tokio::test]
async fn stops_after_authentication_refusal() {
    let expected = registered(Role::Cpe);
    for (fault, error) in [
        ("max_users", "session_limit"),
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
        if let PollError::SessionLimit { retry_after } = actual {
            assert_eq!(retry_after.as_secs(), 60);
        }
        fake.assert_traffic(&["sku", "login"]);
    }
}

#[tokio::test]
async fn logs_out_when_refusing_a_login_redirect_with_a_session() {
    let expected = registered(Role::Cpe);
    for fault in ["offsite_redirect_path_token", "offsite_redirect_body_token"] {
        let fake = Fake::start("SM", fault);
        let pin = fake.discover(&expected).await;
        assert!(matches!(
            fake.poll(&expected, Some(pin)).await,
            Err(PollError::Read(ReadError::Redirect))
        ));
        fake.assert_traffic(&["sku", "login", "logout"]);
    }
}

#[tokio::test]
async fn uses_the_lockout_minutes_left_marker() {
    let expected = registered(Role::Cpe);
    for (fault, minutes) in [
        ("locked", 3),
        ("locked_joined", 3),
        ("locked_singular", 7),
        ("locked_zero", 1),
        ("locked_no_timer", 1),
    ] {
        let fake = Fake::start("SM", fault);
        let pin = fake.discover(&expected).await;
        let result = fake.poll(&expected, Some(pin)).await;
        assert!(
            matches!(result, Err(PollError::AccountLocked { retry_after }) if retry_after.as_secs() == minutes * 60),
            "{fault}"
        );
        fake.assert_traffic(&["sku", "login"]);
    }
}

#[tokio::test]
async fn refuses_forced_password_changes_before_reading_status() {
    let expected = registered(Role::Cpe);
    for fault in [
        "forced_html",
        "forced_msg",
        "forced_error",
        "forced_message",
        "forced_nested",
        "forced_code",
        "forced_text",
        "forced_new_text",
        "forced_bool",
        "forced_int",
        "forced_string",
        "forced_digit",
        "forced_forbidden",
    ] {
        let fake = Fake::start("SM", fault);
        let pin = fake.discover(&expected).await;
        assert!(
            matches!(
                fake.poll(&expected, Some(pin)).await,
                Err(PollError::PasswordChangeRequired)
            ),
            "{fault}"
        );
        fake.assert_traffic(if fault == "forced_html" {
            &["sku", "login"]
        } else {
            &["sku", "login", "logout"]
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
        ("missing_export_settings", "incomplete_native_export"),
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
        if fault == "logout_failed" {
            fake.assert_traffic(&[VERIFIED_TRAFFIC, &["get_param"]].concat());
        } else {
            fake.assert_traffic(VERIFIED_TRAFFIC);
        }
    }
}

#[tokio::test]
async fn accepts_a_success_zero_logout_that_ends_the_session() {
    let expected = registered(Role::Cpe);
    let fake = Fake::start("SM", "logout_zero_released");
    let pin = fake.discover(&expected).await;
    fake.poll(&expected, Some(pin))
        .await
        .expect("read succeeds");
    fake.assert_traffic(&[VERIFIED_TRAFFIC, &["get_param"]].concat());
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

#[tokio::test]
async fn ap_status_fallback_preserves_backup_without_trusting_partial_tables() {
    for fault in ["peers_status", "peers_missing", "peers_invalid"] {
        let fake = Fake::start("AP", fault);
        let expected = registered(Role::Ap);
        let pin = fake.discover(&expected).await;
        let poll = fake.poll(&expected, Some(pin)).await.expect("AP read");
        let ReadOutcome::Verified { identity, .. } = poll.outcome else {
            unreachable!("pinned AP")
        };
        if fault == "peers_status" {
            let peers = identity.peers.expect("status table");
            assert_eq!(peers.len(), 2);
            assert_eq!(peers[0].model.as_deref(), Some("ePMP 4616"));
            assert!(peers[1].model.is_none());
        } else {
            assert!(identity.peers.is_none());
        }
        assert!(poll.native_export.is_some());
        fake.assert_traffic(&[
            "sku",
            "login",
            "get_param",
            "config_export",
            "get_param",
            "logout",
        ]);
    }
}

#[test]
fn peer_model_prefers_the_status_field_and_keeps_the_generic_fallback() {
    let props = serde_json::from_value(serde_json::json!({
        "cambiumAPConnectedSTATable": [
            {"connectedSTAMAC": "02:00:00:00:00:01", "connectedSTAModelName": " SM ", "model": "generic"},
            {"connectedSTAMAC": "02:00:00:00:00:02", "connectedSTAModelName": " ", "model": "legacy"},
            {"connectedSTAMAC": "02:00:00:00:00:03", "model": "legacy"},
            {"connectedSTAMAC": "02:00:00:00:00:04", "connectedSTAModelName": 42}
        ]
    })).expect("peer properties");
    let peers = peers::parse(&props).expect("valid peer table");
    let models: Vec<_> = peers.iter().map(|p| p.model.as_deref()).collect();
    assert_eq!(models, [Some("SM"), Some("legacy"), Some("legacy"), None]);
}

#[test]
fn peer_tables_distinguish_empty_from_unknown_and_reject_ambiguous_targets() {
    use serde_json::json;
    let parse = |rows| {
        peers::parse(
            &serde_json::from_value(json!({"cambiumAPConnectedSTAListTable": rows}))
                .expect("props"),
        )
    };
    assert!(parse(json!([])).expect("empty table").is_empty());
    let row = json!({"connectedSTAListMAC":"02:00:00:00:00:01", "connectedSTAListIP":"192.0.2.11"});
    assert_eq!(
        parse(json!([row])).expect("list")[0].ipv4.as_deref(),
        Some("192.0.2.11")
    );
    for bad in [
        row.clone(),
        json!({"connectedSTAListMAC":"02:00:00:00:00:02", "connectedSTAListIP":"192.0.2.11"}),
        json!({"connectedSTAListMAC":"00:00:00:00:00:00"}),
        json!({"connectedSTAListMAC":"01:00:00:00:00:00"}),
        json!({"connectedSTAListMAC":"malformed"}),
        json!({"connectedSTAListMAC":"02:00:00:00:00:02", "connectedSTAListIP":"127.0.0.1"}),
        json!({"connectedSTAListMAC":"02:00:00:00:00:02", "connectedSTAListIP":"invalid"}),
    ] {
        assert!(parse(json!([row, bad])).is_none());
    }
}

#[tokio::test]
async fn rejected_status_logs_only_the_step_http_status_and_schema() {
    use tracing::instrument::WithSubscriber;

    let fake = Fake::start("SM", "firmware_mismatch");
    let expected = registered(Role::Cpe);
    let pin = fake.discover(&expected).await;
    let log = tempfile::NamedTempFile::new().expect("fixture log");
    let _fallback = tracing::Dispatch::new(tracing::subscriber::NoSubscriber::default());
    let subscriber = tracing_subscriber::fmt()
        .without_time()
        .with_ansi(false)
        .with_target(false)
        .with_max_level(tracing::Level::WARN)
        .with_writer(log.reopen().expect("log writer"))
        .finish();
    let result = fake
        .poll(&expected, Some(pin))
        .with_subscriber(subscriber)
        .await;
    assert!(matches!(
        result,
        Err(PollError::Read(ReadError::IdentityMismatch))
    ));
    let event = std::fs::read_to_string(log.path()).expect("fixture log");
    for field in [
        "cambium.read_rejected",
        "step=\"identity\"",
        "status=200",
        "device_props.cambiumCurrentuImageVersion:string",
    ] {
        assert!(event.contains(field), "missing diagnostic field {field}");
    }
    for value in [
        SERIAL,
        "5.11.1",
        "fake-epmp",
        "127.0.0.1",
        "sysauth",
        "stok",
        "session-",
    ] {
        assert!(!event.contains(value), "unexpected response data");
    }
    fake.assert_traffic(&["sku", "login", "get_param", "logout"]);
}

#[test]
fn any_sku_maps_to_its_generation() {
    for (script, sku, generation, firmware) in [
        (
            "window.sku = 53264;\nwindow.cambiumFWVersion = 'Version 5.10.4';",
            53_264,
            Generation::Ax,
            "5.10.4",
        ),
        (
            "window.sku = 53999;window.cambiumFWVersion = \"Version 5.11.1\";",
            53_999,
            Generation::Ax,
            "5.11.1",
        ),
        (
            "window.sku = 43;\nwindow.systemConfigLanguage = 'en';\nwindow.cambiumFWVersion = 'Version 4.6.2STA';",
            43,
            Generation::Ac,
            "4.6.2STA",
        ),
        (
            "window.sku = 43;window.cambiumFWVersion = 'Version 4.8';",
            43,
            Generation::Ac,
            "4.8",
        ),
        (
            "window.sku = 35;window.cambiumFWVersion = 'Version 5.11.1';",
            35,
            Generation::Ac,
            "5.11.1",
        ),
    ] {
        assert_eq!(
            fingerprint(script.as_bytes()).expect(script),
            (sku, generation, firmware)
        );
    }
    for script in [
        "window.sku = ;window.cambiumFWVersion = 'Version 5.11.1';",
        "window.sku = -1;window.cambiumFWVersion = 'Version 5.11.1';",
        "window.sku = 43;window.cambiumFWVersion = 'Version 4';",
        "window.sku = 43;window.cambiumFWVersion = 'Version 4.6.2 STA';",
        "window.sku = 43;window.cambiumFWVersion = 'Version 4..2';",
        "window.sku = 43;",
    ] {
        assert!(
            matches!(
                fingerprint(script.as_bytes()),
                Err(ReadError::InvalidResponse)
            ),
            "{script}"
        );
    }
    assert!(matches!(
        fingerprint(b"window.cambiumFWVersion = 'Version 5.11.1';"),
        Err(ReadError::IdentityMismatch)
    ));
}

#[test]
fn authenticated_firmware_keeps_the_beta_iteration() {
    assert!(same_reported_firmware("5.12.0-beta2", "5.12.0BETA2"));
    assert!(!same_reported_firmware("5.12.0-beta2", "5.12.0"));
    assert!(!same_reported_firmware("5.12.0-beta2", "5.12.0-beta3"));
    assert!(same_reported_firmware("4.6.2STA", "4.6.2"));
    assert!(same_reported_firmware("4.8.0", "4.8"));
}

#[test]
fn version_core_ignores_only_a_build_suffix() {
    assert_eq!(version_core("4.6.2STA"), Some("4.6.2"));
    assert_eq!(version_core("5.11.1"), Some("5.11.1"));
    assert_eq!(version_core("5.11.1.2"), Some("5.11.1.2"));
    assert_eq!(version_core("5.11"), Some("5.11"));
    assert_eq!(version_core("5.11.1-rc"), Some("5.11.1"));
    assert_eq!(version_core("STA"), None);
}

#[test]
fn ac_exports_do_not_need_ax_only_settings() {
    let mut export: Json = serde_json::from_str(
        &include_str!("native_export.json")
            .replace("AP_OR_SM", "1")
            .replace("PTP_MODE", "0"),
    )
    .expect("fixture");
    let props = export["device_props"].as_object().expect("props").clone();
    for generation in [Generation::Ac, Generation::Ax] {
        assert!(validate_export(&export, &props, Role::Ap, generation).is_ok());
    }
    export["device_props"]
        .as_object_mut()
        .expect("props")
        .remove(AX_EXPORT_SETTINGS[0]);
    assert!(validate_export(&export, &props, Role::Ap, Generation::Ac).is_ok());
    assert!(matches!(
        validate_export(&export, &props, Role::Ap, Generation::Ax),
        Err(PollError::IncompleteExport)
    ));
}

#[tokio::test]
async fn reads_the_serial_from_runtime_status_when_config_lacks_it() {
    let fake = Fake::start("SM", "status_serial");
    let expected = registered(Role::Cpe);
    let pin = fake.discover(&expected).await;
    let result = fake
        .poll(&expected, Some(pin))
        .await
        .expect("poll verified device");
    let ReadOutcome::Verified { identity, .. } = result.outcome else {
        unreachable!("approved pin must allow poll");
    };
    assert_eq!(identity.serial, SERIAL);
    fake.assert_traffic(&[
        "sku",
        "login",
        "get_param",
        "get_param",
        "config_export",
        "logout",
    ]);
}

#[tokio::test]
async fn uses_the_epmp_msn_and_the_post_login_hardware_model() {
    let fake = Fake::start("SM", "msn_serial");
    let expected = registered(Role::Cpe);
    let pin = fake.discover(&expected).await;
    let result = fake.poll(&expected, Some(pin)).await.expect("verified");
    let ReadOutcome::Verified { identity, .. } = result.outcome else {
        unreachable!("approved pin must allow poll");
    };
    assert_eq!(
        (identity.serial.as_str(), identity.model.as_str()),
        (SERIAL, "ePMP AX")
    );
    fake.assert_traffic(VERIFIED_TRAFFIC);
}

#[tokio::test]
async fn post_login_hardware_model_overrides_the_sku_hint() {
    for (fault, traffic) in [
        ("hw_model_ac", &["sku", "login", "get_param", "logout"][..]),
        (
            "hw_model_legacy",
            &["sku", "login", "get_param", "logout"][..],
        ),
    ] {
        let fake = Fake::start("SM", fault);
        let expected = registered(Role::Cpe);
        let pin = fake.discover(&expected).await;
        assert!(
            matches!(
                fake.poll(&expected, Some(pin)).await,
                Err(PollError::Read(ReadError::IdentityMismatch))
            ),
            "{fault}"
        );
        fake.assert_traffic(traffic);
    }
}

#[test]
fn hardware_model_names_map_to_generations() {
    for (name, expected) in [
        (
            Some("5 GHz ePMP3000L (FCC)"),
            HwModel::Generation(Generation::Ac),
        ),
        (Some("ePMP 3000 MP"), HwModel::Generation(Generation::Ac)),
        (Some("Force 300-25"), HwModel::Generation(Generation::Ac)),
        (Some("F300-13L"), HwModel::Generation(Generation::Ac)),
        (
            Some("5 GHz ePMP 4616 (FCC)"),
            HwModel::Generation(Generation::Ax),
        ),
        (Some("ePMP4500C"), HwModel::Generation(Generation::Ax)),
        (Some("Force 425"), HwModel::Generation(Generation::Ax)),
        (Some("5 GHz ePMP 1000 GPS (FCC)"), HwModel::Legacy),
        (Some("Force 180"), HwModel::Legacy),
        (Some("Force 200"), HwModel::Legacy),
        (Some("Force 130"), HwModel::Unknown),
        (Some(""), HwModel::Unknown),
        (None, HwModel::Unknown),
    ] {
        assert_eq!(HwModel::from_name(name), expected, "{name:?}");
    }
}

#[test]
fn logout_sends_the_web_ui_session_cookies() {
    let mut session = Session {
        stok: "abc123".to_owned(),
        cookie: HeaderValue::from_static("sysauth_192.0.2.1_443=xyz"),
        role: login::login_role(&serde_json::from_str(r#"{"userRole":"admin"}"#).unwrap()),
    };
    assert_eq!(
        login::logout_cookies(&session, 443).unwrap(),
        "sysauth_192.0.2.1_443=xyz; stok_443=abc123; usernameType_443=admin"
    );
    session.role = login::login_role(&serde_json::from_str(r#"{"userRole":"a;b"}"#).unwrap());
    assert_eq!(
        login::logout_cookies(&session, 8443).unwrap(),
        "sysauth_192.0.2.1_443=xyz; stok_8443=abc123"
    );
}

#[test]
fn rejects_invalid_or_unrelated_radio_addresses() {
    for value in [
        "",
        "02:00:00:00:00",
        "01:00:00:00:00:01",
        "00:00:00:00:00:00",
        "ff:ff:ff:ff:ff:ff",
        "02:aa:bb:cc:dd:gg",
        "02:aa:bb:cc:dd:ee:ff",
    ] {
        let props = serde_json::json!({
            "cambiumWirelessMACAddress": value,
            "cambiumLANMACAddress": "02:11:22:33:44:55",
            "connectedSTAMAC": "02:11:22:33:44:66"
        });
        assert_eq!(peers::wireless_mac(props.as_object().unwrap()), None);
    }
}
