#![allow(clippy::unwrap_used)]

//! Loopback HTTPS proof for the Tachyon driver and the shared engine.

use std::{
    net::SocketAddr,
    sync::{Arc, Mutex},
    time::Duration,
};

use rustls::pki_types::{CertificateDer, PrivateKeyDer, pem::PemObject};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use tokio::{
    io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader},
    net::TcpListener,
    task::JoinHandle,
};

use super::*;
use crate::{
    admission::ClaimWriter,
    bootstrap::storage::Database,
    queue::LeaseRequest,
    read_contract::{ExpectedIdentity, Role},
};

const CERT: &str = include_str!("../devices/read_contract/tls/testdata/ee_cert.pem");
const KEY: &str = include_str!("../devices/read_contract/tls/testdata/ee_key.pem");
const FIRMWARE: &str = "1.15.2.55273";
const SERIAL: &str = "FAKE-TACHYON-PATCH";

/// The production inventory rule requires port 443. This test driver allows
/// a loopback fake and keeps every other Tachyon behavior.
struct Loopback<'a>(TachyonDriver<'a>);

const LOOPBACK: Inventory = Inventory {
    vendor: "tachyon",
    address_allowed: |address| address.ip().is_loopback(),
};

impl ConfigApplyDriver for Loopback<'_> {
    type Prepared = PreparedNtp;

    const INVENTORY: Inventory = LOOPBACK;

    fn approval_key(&self) -> &str {
        self.0.approval_key()
    }

    fn read(
        &self,
        target: &Target<'_>,
        credential: &Credential<'_>,
        firmware: &str,
    ) -> impl Future<Output = Result<Value, ReadError>> + Send {
        self.0.read(target, credential, firmware)
    }

    fn prepare(
        &self,
        target_id: i64,
        target: &Target<'_>,
        credential: &Credential<'_>,
        firmware: &str,
    ) -> impl Future<Output = Result<PreparedNtp, ReadError>> + Send {
        self.0.prepare(target_id, target, credential, firmware)
    }
}

#[derive(Default)]
struct FakeAp {
    model: &'static str,
    document: Value,
    posts: Vec<String>,
    /// Drop every connection, as after a change that cuts management.
    lost: bool,
}

fn fixture() -> Value {
    serde_json::from_str(include_str!(
        "../../../tests/fixtures/tachyon/switch_config.json"
    ))
    .unwrap()
}

fn pin() -> [u8; 32] {
    let cert = CertificateDer::from_pem_slice(CERT.as_bytes()).unwrap();
    Sha256::digest(cert.as_ref()).into()
}

async fn serve(ap: Arc<Mutex<FakeAp>>) -> (SocketAddr, JoinHandle<()>) {
    let cert = CertificateDer::from_pem_slice(CERT.as_bytes()).unwrap();
    let key = PrivateKeyDer::from_pem_slice(KEY.as_bytes()).unwrap();
    let config = rustls::ServerConfig::builder_with_protocol_versions(&[
        &rustls::version::TLS13,
        &rustls::version::TLS12,
    ])
    .with_no_client_auth()
    .with_single_cert(vec![cert], key)
    .unwrap();
    let acceptor = tokio_rustls::TlsAcceptor::from(Arc::new(config));
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let handle = tokio::spawn(async move {
        loop {
            let Ok((socket, _)) = listener.accept().await else {
                return;
            };
            let acceptor = acceptor.clone();
            let ap = Arc::clone(&ap);
            tokio::spawn(async move {
                if ap.lock().unwrap().lost {
                    return;
                }
                let Ok(stream) = acceptor.accept(socket).await else {
                    return;
                };
                let _ = reply(stream, &ap).await;
            });
        }
    });
    (address, handle)
}

async fn reply(
    stream: tokio_rustls::server::TlsStream<tokio::net::TcpStream>,
    ap: &Mutex<FakeAp>,
) -> std::io::Result<()> {
    let mut stream = BufReader::new(stream);
    let mut line = String::new();
    stream.read_line(&mut line).await?;
    let mut parts = line.split_whitespace();
    let (method, path) = (
        parts.next().unwrap_or_default().to_owned(),
        parts.next().unwrap_or_default().to_owned(),
    );
    let mut length = 0;
    loop {
        let mut header = String::new();
        if stream.read_line(&mut header).await? == 0 || header == "\r\n" {
            break;
        }
        if let Some((name, value)) = header.split_once(':')
            && name.eq_ignore_ascii_case("content-length")
        {
            length = value.trim().parse().unwrap_or(0);
        }
    }
    let mut body = vec![0; length];
    stream.read_exact(&mut body).await?;
    let reply = {
        let mut ap = ap.lock().unwrap();
        match (method.as_str(), path.as_str()) {
            ("POST", "/cgi.lua/login") => json!({}),
            ("GET", "/cgi.lua/status?type=system") => json!({"system": {
                "model": ap.model, "serial": SERIAL, "uptime": 100,
                "version": {"firmux": FIRMWARE},
            }}),
            ("GET", path) if path.starts_with("/cgi.lua/status?type=wireless") => {
                json!({"wireless": {"vaps": [{"operationMode": "ap"}]}})
            }
            ("GET", "/cgi.lua/config") => ap.document.clone(),
            ("POST", "/cgi.lua/config" | "/cgi.lua/config?dry_run=true") => {
                ap.posts.push(path.clone());
                if path == "/cgi.lua/config" {
                    ap.document = serde_json::from_slice(&body).unwrap_or_default();
                }
                json!({"success": true})
            }
            _ => json!({"statusCode": 404}),
        }
        .to_string()
    };
    let stream = stream.get_mut();
    stream
        .write_all(
            format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\
                 Set-Cookie: token=fixture\r\nConnection: close\r\n\r\n{reply}",
                reply.len()
            )
            .as_bytes(),
        )
        .await?;
    stream.shutdown().await
}

fn identity() -> ExpectedIdentity {
    ExpectedIdentity {
        model: "TNA-301".into(),
        role: Role::Ap,
        verified_serial: Some(SERIAL.into()),
    }
}

fn target(address: SocketAddr, expected: &ExpectedIdentity) -> Target<'_> {
    Target {
        address,
        approved_pin: Some(pin()),
        expected,
        deadline: tokio::time::Instant::now() + Duration::from_secs(10),
    }
}

const CREDENTIAL: Credential<'static> = Credential {
    username: "fixture-user",
    password: "fixture-device-password",
};

/// The NTP bench path and the config job path with syslog.
fn field_cases() -> [SafeFields; 2] {
    [
        SafeFields {
            ntp: Some("192.0.2.9".into()),
            ..SafeFields::default()
        },
        SafeFields {
            ntp: Some("192.0.2.9".into()),
            syslog: Some("192.0.2.50".into()),
            ..SafeFields::default()
        },
    ]
}

fn desired(fields: &SafeFields) -> Value {
    crate::tachyon_reader::write::prepare_fields(&fixture(), fields).unwrap()
}

#[tokio::test]
async fn driver_prepares_dry_runs_sends_and_reads_back_each_field() {
    for fields in field_cases() {
        let ap = Arc::new(Mutex::new(FakeAp {
            model: "TNA-301",
            document: fixture(),
            ..FakeAp::default()
        }));
        let (address, server) = serve(Arc::clone(&ap)).await;
        let expected = identity();
        let target = target(address, &expected);
        let driver = TachyonDriver { fields: &fields };
        let prepared = driver
            .prepare(1, &target, &CREDENTIAL, FIRMWARE)
            .await
            .unwrap();
        let desired = desired(&fields);
        assert_eq!(prepared.before(), &fixture(), "{fields:?}");
        assert_eq!(prepared.desired(), &desired, "{fields:?}");
        assert_ne!(prepared.before(), prepared.desired(), "{fields:?}");

        PreparedApply::validate(&prepared).await.unwrap();
        assert_eq!(ap.lock().unwrap().document, fixture(), "{fields:?}");
        let permit = DispatchPermit {
            job: 1,
            target: 1,
            attempt: 1,
        };
        PreparedApply::send(prepared, permit).await.unwrap();
        assert_eq!(
            ap.lock().unwrap().posts,
            ["/cgi.lua/config?dry_run=true", "/cgi.lua/config"]
        );
        let readback = driver.read(&target, &CREDENTIAL, FIRMWARE).await.unwrap();
        assert_eq!(readback, desired, "{fields:?}");
        server.abort();
    }
}

#[tokio::test]
async fn driver_fails_closed_before_any_post() {
    let expected = identity();
    // An unproven model (TNS-100 switch) never reaches prepare.
    let ap = Arc::new(Mutex::new(FakeAp {
        model: "TNS-100",
        document: fixture(),
        ..FakeAp::default()
    }));
    let (address, server) = serve(Arc::clone(&ap)).await;
    let [fields, _] = field_cases();
    let driver = TachyonDriver { fields: &fields };
    assert!(
        driver
            .prepare(1, &target(address, &expected), &CREDENTIAL, FIRMWARE)
            .await
            .is_err()
    );
    // A device without an NTP server list rejects the write.
    let mut document = fixture();
    document["services"]["ntp"]["servers"] = json!([]);
    ap.lock().unwrap().model = "TNA-301";
    ap.lock().unwrap().document = document;
    assert!(matches!(
        driver
            .prepare(1, &target(address, &expected), &CREDENTIAL, FIRMWARE)
            .await,
        Err(ReadError::InvalidResponse)
    ));
    assert!(
        READER
            .prepare(1, &target(address, &expected), &CREDENTIAL, FIRMWARE)
            .await
            .is_err()
    );
    assert_eq!(ap.lock().unwrap().posts, Vec::<String>::new());
    server.abort();
}

#[derive(Debug, PartialEq)]
enum Device {
    /// The device kept the baseline.
    Baseline,
    /// The device applied the desired document.
    Desired,
    /// Manager cannot open a session after apply.
    Lost,
}

/// Commit an attempt with the encrypted proof, then resolve it through the
/// shared engine against a loopback device in the given state.
#[expect(
    clippy::too_many_lines,
    reason = "Keep the committed attempt fixture next to its recovery"
)]
async fn recover(fields: &SafeFields, device: Device) -> (bool, Value) {
    let directory = tempfile::tempdir().unwrap();
    let database = Database::open(&directory.path().join("data/manager.db"))
        .await
        .unwrap();
    let store = SecretStore::open(
        database.pool().clone(),
        directory.path().join("keys"),
        directory.path().join("backups"),
    )
    .await
    .unwrap();
    let key = store.setup(false).await.unwrap();
    store
        .verify(&key, &crate::auth::Admin::for_test())
        .await
        .unwrap();

    let before = fixture();
    let desired = desired(fields);
    let ap = Arc::new(Mutex::new(FakeAp {
        model: "TNA-301",
        lost: device == Device::Lost,
        document: if device == Device::Desired {
            desired.clone()
        } else {
            before.clone()
        },
        ..FakeAp::default()
    }));
    let (address, server) = serve(Arc::clone(&ap)).await;
    let expected = identity();
    let target = target(address, &expected);

    let now = ClockReading {
        utc_ms: 1_000,
        monotonic: std::time::Instant::now(),
    };
    let lease = LeaseRequest::new("recovery", now, 11_000)
        .unwrap()
        .lease("1", 1, 2);
    let mut tx = database.pool().begin().await.unwrap();
    sqlx::raw_sql(
        "INSERT INTO sites (id, name) VALUES (1, 'test');
         INSERT INTO secret_versions VALUES ('fixture', 1, 'verified', 1, 'fixture');",
    )
    .execute(&mut *tx)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO devices (id, ip, site_id, vendor, model, role, secret_id, secret_version,
                              verified_serial, firmware_version, pinned_fingerprint)
         VALUES (1, '127.0.0.1', 1, 'tachyon', 'TNA-301', 'ap', 'fixture', 1, ?, ?, ?)",
    )
    .bind(SERIAL)
    .bind(FIRMWARE)
    .bind(pin().as_slice())
    .execute(&mut *tx)
    .await
    .unwrap();
    sqlx::raw_sql(
        "INSERT INTO audit_events (id, actor, request_id, action)
         VALUES (100, 'operator', 'test', 'write');
         INSERT INTO queue_jobs VALUES (1, 'config:test', '1', 'uncertain', 0, 0);
         INSERT INTO queue_site_leases VALUES ('1', 1, 'recovery', 11000, 2);
         INSERT INTO config_job_admission
            (job_id, actor_id, actor, request_id, intent_digest, intent_json, target_ids,
             dispatch_target_id, dispatch_audit_id, dispatch_window_start_date,
             dispatch_window_cutoff_at)
         VALUES (1, 1, 'operator', 'test', X'01', '{}', '[1]', 1, 100, '2020-12-09', 10000);",
    )
    .execute(&mut *tx)
    .await
    .unwrap();
    let pre = driver::PrePush {
        inventory: LOOPBACK,
        target: &target,
        firmware: FIRMWARE,
        server: fields.ntp.as_deref().unwrap(),
        before: &before,
        desired: &desired,
    };
    let proof = driver::capture_proof(&store, &mut tx, &pre).await.unwrap();
    sqlx::query(
        "INSERT INTO config_write_attempts
            (id, job_id, target_id, ap_id, lease_generation, intent_digest, started_at, config_proof)
         VALUES (100, 1, 1, 1, 1, X'01', 1, ?)",
    )
    .bind(proof)
    .execute(&mut *tx)
    .await
    .unwrap();
    tx.commit().await.unwrap();

    let queue = Queue::new(database.pool().clone(), ClaimWriter, || now)
        .await
        .unwrap();
    let resolved = queue
        .recover_config(
            &Loopback(READER),
            &store,
            &lease,
            &target,
            &CREDENTIAL,
            FIRMWARE,
            || now,
        )
        .await
        .unwrap();
    let status = crate::executor::status(database.pool(), 1)
        .await
        .unwrap()
        .unwrap()
        .0;
    assert_eq!(ap.lock().unwrap().posts, Vec::<String>::new());
    server.abort();
    (resolved, status["attempt"].clone())
}

#[tokio::test]
async fn full_readback_of_the_desired_document_records_success_with_post_push() {
    for fields in field_cases() {
        let (resolved, attempt) = recover(&fields, Device::Desired).await;
        assert!(resolved, "{fields:?}");
        assert_eq!(attempt["state"], "succeeded", "{fields:?}");
        assert!(attempt["post_push"]["id"].is_i64(), "{fields:?}");
    }
}

#[tokio::test]
async fn baseline_readback_keeps_the_attempt_pending() {
    for fields in field_cases() {
        let (resolved, attempt) = recover(&fields, Device::Baseline).await;
        assert!(!resolved, "{fields:?}");
        assert_eq!(attempt["state"], "recovery_pending", "{fields:?}");
        assert!(attempt.get("post_push").is_none(), "{fields:?}");
    }
}

#[tokio::test]
async fn lost_session_after_apply_keeps_each_field_pending() {
    for fields in field_cases() {
        let (resolved, attempt) = recover(&fields, Device::Lost).await;
        assert!(!resolved, "{fields:?}");
        assert_eq!(attempt["state"], "recovery_pending", "{fields:?}");
    }
}

#[tokio::test]
async fn production_inventory_rejects_loopback_switch_and_unproven_models() {
    // The device rows match exactly, so only the registry rejects the
    // models without config write support.
    use crate::read_contract::ExpectedIdentity;
    let directory = tempfile::tempdir().unwrap();
    let database = Database::open(&directory.path().join("data/manager.db"))
        .await
        .unwrap();
    sqlx::raw_sql("INSERT INTO sites (id, name) VALUES (1, 'test');")
        .execute(database.pool())
        .await
        .unwrap();
    let cases = [
        ("192.0.2.5:8443", "TNA-301", Role::Ap, TACHYON, false),
        ("192.0.2.1:443", "TNA-301", Role::Ap, TACHYON, true),
        ("192.0.2.2:443", "TNA-301", Role::Cpe, TACHYON, true),
        ("192.0.2.3:443", "TNS-100", Role::Switch, TACHYON, false),
        ("192.0.2.4:443", "TNS-100", Role::Ap, TACHYON, false),
        ("127.0.0.2:8443", "TNA-301", Role::Ap, LOOPBACK, true),
        ("192.0.2.6:443", "TNA-303L-65-LIB", Role::Ap, TACHYON, false),
        ("192.0.2.7:443", "TNA-305A", Role::Ap, TACHYON, false),
        ("192.0.2.8:443", "TNA-305X", Role::Ap, TACHYON, false),
    ];
    let [ntp, _] = field_cases();
    let (before, desired) = (fixture(), desired(&ntp));
    for (id, (address, model, role, inventory, allowed)) in (1_i64..).zip(cases) {
        let address: SocketAddr = address.parse().unwrap();
        let serial = format!("{SERIAL}-{id}");
        let stored_role = match role {
            Role::Ap => "ap",
            Role::Cpe => "cpe",
            Role::Router | Role::Switch => "switch",
        };
        sqlx::query("INSERT INTO secret_versions VALUES (?, 1, 'verified', 1, 'fixture')")
            .bind(&serial)
            .execute(database.pool())
            .await
            .unwrap();
        sqlx::query(
            "INSERT INTO devices (id, ip, site_id, vendor, model, role, secret_id, secret_version,
                                  verified_serial, firmware_version, pinned_fingerprint,
                                  parent_device_id)
             VALUES (?1, ?2, 1, 'tachyon', ?3, ?4, ?5, 1, ?5, ?6, ?7,
                     CASE WHEN ?4 = 'cpe' THEN 2 END)",
        )
        .bind(id)
        .bind(address.ip().to_string())
        .bind(model)
        .bind(stored_role)
        .bind(&serial)
        .bind(FIRMWARE)
        .bind(pin().as_slice())
        .execute(database.pool())
        .await
        .unwrap();
        let expected = ExpectedIdentity {
            model: model.into(),
            role,
            verified_serial: Some(serial),
        };
        let target = target(address, &expected);
        // The NTP permit checks inventory through its pre-push capture.
        let pre = driver::PrePush {
            inventory,
            target: &target,
            firmware: FIRMWARE,
            server: ntp.ntp.as_deref().unwrap(),
            before: &before,
            desired: &desired,
        };
        let mut tx = database.pool().begin().await.unwrap();
        let matched = pre.matches_inventory(&mut tx, id).await.unwrap();
        assert_eq!(matched, allowed, "{address} {model} {role:?}");
    }
}

#[tokio::test]
async fn config_fence_rejects_a_switch_that_otherwise_matches() {
    let pool = sqlx::SqlitePool::connect("sqlite::memory:").await.unwrap();
    crate::bootstrap::storage::MIGRATIONS
        .run(&pool)
        .await
        .unwrap();
    sqlx::raw_sql(
        "INSERT INTO sites (id, name) VALUES (1, 'test');
         INSERT INTO secret_versions VALUES ('fixture', 1, 'verified', 1, 'fixture');
         INSERT INTO secret_versions VALUES ('switch', 1, 'verified', 1, 'switch');
         INSERT INTO devices (id, ip, site_id, vendor, model, role, secret_id, secret_version,
                              verified_serial, firmware_version, pinned_fingerprint)
         VALUES (1, '192.0.2.1', 1, 'tachyon', 'TNA-301', 'ap', 'fixture', 1,
                 'serial-1', '1.12.9.54736', zeroblob(32)),
                (2, '192.0.2.2', 1, 'tachyon', 'TNS-100', 'switch', 'switch', 1,
                 'serial-2', '1.12.9.54736', zeroblob(32));",
    )
    .execute(&pool)
    .await
    .unwrap();
    let mut tx = pool.begin().await.unwrap();
    for (id, ip, model, role, serial, expected) in [
        (1, "192.0.2.1", "TNA-301", Role::Ap, "serial-1", true),
        (2, "192.0.2.2", "TNS-100", Role::Switch, "serial-2", false),
    ] {
        let identity = ExpectedIdentity {
            model: model.into(),
            role,
            verified_serial: Some(serial.into()),
        };
        let target = Target {
            address: format!("{ip}:443").parse().unwrap(),
            approved_pin: Some([0; 32]),
            expected: &identity,
            deadline: tokio::time::Instant::now() + std::time::Duration::from_secs(5),
        };
        assert_eq!(
            matches_inventory(&mut tx, id, &target, "1.12.9.54736")
                .await
                .unwrap(),
            expected,
            "{model}"
        );
    }
}
