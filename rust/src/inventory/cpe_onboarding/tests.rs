use std::{future::Future, net::IpAddr, time::Instant};

use sqlx::SqliteConnection;
use tempfile::TempDir;
use zeroize::Zeroizing;

use super::*;
use crate::{
    auth::InventoryActor,
    bootstrap::inventory::{
        Change, DeviceInput, Role,
        observation::{PollCommit, PollResult},
        tests::inventory,
    },
    queue::{ClaimAudit, ClaimEvent, ClockReading, LeaseRequest, Queue},
    read_contract::{DiscoveredIdentity, Identity, ReadError},
};

struct Fixture {
    _root: TempDir,
    inventory: Inventory,
    ap_id: i64,
    site: i64,
}

impl Fixture {
    async fn new() -> Self {
        let root = tempfile::tempdir().unwrap();
        let (inventory, actor, site) = inventory(&root).await;
        let ap_id = inventory
            .change(
                &actor,
                Change::SaveDevice(
                    None,
                    DeviceInput {
                        ip: "192.0.2.1".parse::<IpAddr>().unwrap(),
                        site_id: Some(site),
                        vendor: Some("tachyon".into()),
                        model: Some("TNA-303X".into()),
                        role: Some(Role::Ap),
                        parent_device_id: None,
                        username: Some(Zeroizing::new("ap-user".into())),
                        password: Some(Zeroizing::new("ap-password".into())),
                        approved_fingerprint: None,
                        approved_endpoint: None,
                    },
                ),
            )
            .await
            .unwrap();
        Self {
            _root: root,
            inventory,
            ap_id,
            site,
        }
    }

    fn input<'a>(
        &'a self,
        credential: &'a [u8],
        verified: Option<VerifiedAutoCpe>,
    ) -> AutoOnboardCpe<'a> {
        AutoOnboardCpe {
            ap_id: self.ap_id,
            ap_revision: 0,
            site_id: self.site,
            ap_ip: "192.0.2.1",
            ap_secret_version: 1,
            ip: "192.0.2.50",
            mac: "02:00:00:00:00:50",
            vendor: "tachyon",
            model: "TNA-301",
            pin: [7_u8; 32],
            credential,
            verified,
        }
    }

    async fn row(&self, id: i64) -> (String, i64, i64, String, String, String, Option<String>) {
        sqlx::query_as(
            "SELECT ip, site_id, parent_device_id, vendor, model, role, last_error
             FROM devices WHERE id = ?",
        )
        .bind(id)
        .fetch_one(&self.inventory.store.database)
        .await
        .unwrap()
    }
}

#[tokio::test]
async fn verified_auto_onboard_creates_linked_cpe_with_pin_and_audit() {
    let fixture = Fixture::new().await;
    let credential = br#"{"username":"ap-user","password":"ap-password"}"#.to_vec();
    let id = fixture
        .inventory
        .auto_onboard_cpe(fixture.input(
            &credential,
            Some(VerifiedAutoCpe {
                serial: "fixture-serial".into(),
                firmware: "1.2.3".into(),
                observed_at: 1_800_000_000,
                interface_macs: vec!["02:00:00:00:00:50".into()],
            }),
        ))
        .await
        .unwrap()
        .unwrap();
    let row = fixture.row(id).await;
    assert_eq!(
        row,
        (
            "192.0.2.50".into(),
            fixture.site,
            fixture.ap_id,
            "tachyon".into(),
            "TNA-301".into(),
            "cpe".into(),
            None,
        )
    );
    let pin: Vec<u8> = sqlx::query_scalar("SELECT pinned_fingerprint FROM devices WHERE id = ?")
        .bind(id)
        .fetch_one(&fixture.inventory.store.database)
        .await
        .unwrap();
    assert_eq!(pin, vec![7_u8; 32]);
    let (approver, serial, firmware): (String, String, String) = sqlx::query_as(
        "SELECT pin_approved_by, verified_serial, firmware_version FROM devices WHERE id = ?",
    )
    .bind(id)
    .fetch_one(&fixture.inventory.store.database)
    .await
    .unwrap();
    assert_eq!(approver, format!("ap-peer:{}", fixture.ap_id));
    assert_eq!(
        (serial.as_str(), firmware.as_str()),
        ("fixture-serial", "1.2.3")
    );
    let mac_count: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM device_radio_macs WHERE device_id = ? AND mac = ?",
    )
    .bind(id)
    .bind("02:00:00:00:00:50")
    .fetch_one(&fixture.inventory.store.database)
    .await
    .unwrap();
    assert_eq!(mac_count, 1);
    let audit: (String, String) = sqlx::query_as(
        "SELECT actor, target FROM audit_events WHERE action = 'cpe.auto_discovered'",
    )
    .fetch_one(&fixture.inventory.store.database)
    .await
    .unwrap();
    assert_eq!(
        audit,
        (format!("ap-peer:{}", fixture.ap_id), "192.0.2.50".into())
    );
    // The staged secret is a copy: rotating it must not touch the AP secret.
    let ap_secret: String = sqlx::query_scalar("SELECT secret_id FROM devices WHERE id = ?")
        .bind(fixture.ap_id)
        .fetch_one(&fixture.inventory.store.database)
        .await
        .unwrap();
    let cpe_secret: String = sqlx::query_scalar("SELECT secret_id FROM devices WHERE id = ?")
        .bind(id)
        .fetch_one(&fixture.inventory.store.database)
        .await
        .unwrap();
    assert_ne!(ap_secret, cpe_secret);
}

#[tokio::test]
async fn auth_failed_auto_onboard_still_creates_linked_cpe() {
    let fixture = Fixture::new().await;
    let credential = br#"{"username":"ap-user","password":"wrong"}"#.to_vec();
    let mut input = fixture.input(&credential, None);
    input.model = "unknown";
    let id = fixture
        .inventory
        .auto_onboard_cpe(input)
        .await
        .unwrap()
        .unwrap();
    let row = fixture.row(id).await;
    assert_eq!(row.2, fixture.ap_id);
    assert_eq!(row.4, "unknown");
    assert_eq!(row.6.as_deref(), Some("authentication_failed"));
    // Wrong parent credentials must not hammer the CPE every poll cycle:
    // the first retry waits 24 hours or a `SaveDevice` credential edit.
    let (next_poll_at, now): (i64, i64) =
        sqlx::query_as("SELECT next_poll_at, unixepoch() FROM devices WHERE id = ?")
            .bind(id)
            .fetch_one(&fixture.inventory.store.database)
            .await
            .unwrap();
    assert!(
        now + 86_300 <= next_poll_at && next_poll_at <= now + 86_400,
        "next_poll_at {next_poll_at} is not about 24h after {now}"
    );
    let audit: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM audit_events WHERE action = 'cpe.auto_discovered_auth_failed'",
    )
    .fetch_one(&fixture.inventory.store.database)
    .await
    .unwrap();
    assert_eq!(audit, 1);
    // A second attempt with the same MAC or IP creates nothing.
    let again = fixture
        .inventory
        .auto_onboard_cpe(fixture.input(&credential, None))
        .await
        .unwrap();
    assert_eq!(again, None);
    let count: i64 = sqlx::query_scalar("SELECT count(*) FROM devices WHERE role = 'cpe'")
        .fetch_one(&fixture.inventory.store.database)
        .await
        .unwrap();
    assert_eq!(count, 1);
}

#[tokio::test]
async fn stale_ap_fence_blocks_auto_onboard() {
    let fixture = Fixture::new().await;
    let credential = b"fixture-credential".to_vec();
    let mut input = fixture.input(&credential, None);
    input.ap_revision = 99;
    let created = fixture.inventory.auto_onboard_cpe(input).await.unwrap();
    assert_eq!(created, None);
    let _actor = InventoryActor::for_test();
}

struct TestAudit;

impl ClaimAudit for TestAudit {
    fn record_claim(
        &self,
        _: &mut SqliteConnection,
        _: ClaimEvent<'_>,
    ) -> impl Future<Output = sqlx::Result<()>> {
        std::future::ready(Ok(()))
    }
}

async fn claim_and_record(
    queue: &Queue<TestAudit>,
    inventory: &Inventory,
    id: i64,
    now: ClockReading,
    result: PollResult,
) -> PollCommit {
    let revision: i64 = sqlx::query_scalar("SELECT poll_revision FROM devices WHERE id = ?")
        .bind(id)
        .fetch_one(&inventory.store.database)
        .await
        .unwrap();
    let device = inventory
        .poll_device(id, revision)
        .await
        .unwrap()
        .expect("device must be pollable");
    let request = LeaseRequest::new("test-poll", now, now.utc_ms + 10_000).unwrap();
    let lease = queue
        .claim_poll(id, revision, &device.site_id.to_string(), &request, || now)
        .await
        .unwrap()
        .expect("claim must succeed");
    let fence = device.fence();
    inventory
        .record_poll_status(
            queue,
            &lease,
            &fence,
            jiff::Timestamp::now().as_second() - 2,
            &result,
            || now,
        )
        .await
        .unwrap()
}

fn credential_rotation_input(site: i64, ap_id: i64) -> DeviceInput {
    DeviceInput {
        ip: "192.0.2.50".parse::<IpAddr>().unwrap(),
        site_id: Some(site),
        vendor: Some("unknown".into()),
        model: Some("unknown".into()),
        role: Some(Role::Cpe),
        parent_device_id: Some(ap_id),
        username: Some(Zeroizing::new("cpe-user".into())),
        password: Some(Zeroizing::new("cpe-password".into())),
        approved_fingerprint: None,
        approved_endpoint: None,
    }
}

fn verified_rotated_cpe_result() -> PollResult {
    PollResult::Verified {
        identity: Identity {
            model: "TNA-301".into(),
            serial: "rotated-serial".into(),
            role: crate::read_contract::Role::Cpe,
            firmware: "4.0".into(),
            interface_macs: vec!["02:00:00:00:00:50".into()],
            peers: None,
        },
        discovered: Some(DiscoveredIdentity {
            vendor: "tachyon".into(),
            model: "TNA-301".into(),
            role: crate::read_contract::Role::Cpe,
        }),
    }
}

fn clock_at(offset_ms: i64) -> ClockReading {
    ClockReading {
        utc_ms: jiff::Timestamp::now().as_millisecond() + offset_ms,
        monotonic: Instant::now(),
    }
}

async fn topology_cpe(inventory: &Inventory) -> serde_json::Value {
    use axum::{
        body::{Body, to_bytes},
        http::Request,
    };
    use hyper::service::Service;
    use hyper_util::service::TowerToHyperService;

    let app = TowerToHyperService::new(super::super::router(inventory.clone()));
    let request = Request::get("/api/topology").body(Body::empty()).unwrap();
    let response = app.call(request).await.unwrap();
    assert!(response.status().is_success());
    let body = to_bytes(response.into_body(), 65_536).await.unwrap();
    let topology: serde_json::Value = serde_json::from_slice(&body).unwrap();
    let ap = &topology["sites"][0]["aps"][0];
    assert_eq!(ap.get("peer_hint"), Some(&serde_json::Value::Null));
    ap["cpes"][0].clone()
}

async fn check_unverified_peer_hints(fixture: &Fixture) {
    assert_eq!(
        topology_cpe(&fixture.inventory).await.get("peer_hint"),
        Some(&serde_json::Value::Null)
    );
    let ap = fixture
        .inventory
        .poll_device(fixture.ap_id, 0)
        .await
        .unwrap()
        .unwrap();
    let mut peer = crate::read_contract::AssociatedPeer {
        mac: "02:00:00:00:00:50".into(),
        ipv4: Some("192.0.2.50".into()),
        model: Some("TNA-303X".into()),
        firmware: None,
        system_name: None,
    };
    fixture
        .inventory
        .record_peer_hint(&ap.fence(), &peer.mac, "192.0.2.50".parse().unwrap(), &peer)
        .await
        .unwrap();
    assert_eq!(
        topology_cpe(&fixture.inventory).await["peer_hint"],
        serde_json::json!({"model":"TNA-303X"})
    );
    peer.firmware = Some("1.15.2.55273".into());
    peer.system_name = Some("roof".into());
    fixture
        .inventory
        .record_peer_hint(&ap.fence(), &peer.mac, "192.0.2.50".parse().unwrap(), &peer)
        .await
        .unwrap();
    let row = topology_cpe(&fixture.inventory).await;
    assert_eq!(
        row["peer_hint"],
        serde_json::json!({
            "model": "TNA-303X", "firmware": "1.15.2.55273", "system_name": "roof"
        })
    );
    assert_eq!(row["vendor"], "unknown");
    assert_eq!(row["model"], "unknown");
    assert!(row["firmware_version"].is_null() && row["hostname"].is_null());
    let spec = crate::devices::registry::find_model(
        row["vendor"].as_str().unwrap(),
        row["model"].as_str().unwrap(),
    );
    assert!(!spec.is_some_and(|m| m.supports_firmware || m.supports_config_write));
}

#[tokio::test]
async fn auth_failed_auto_cpe_recovers_after_credential_rotation() {
    let fixture = Fixture::new().await;
    let credential = br#"{"username":"ap-user","password":"wrong"}"#.to_vec();
    let mut input = fixture.input(&credential, None);
    input.vendor = "unknown";
    input.model = "unknown";
    let id = fixture
        .inventory
        .auto_onboard_cpe(input)
        .await
        .unwrap()
        .unwrap();
    check_unverified_peer_hints(&fixture).await;
    let queue = Queue::new(fixture.inventory.store.database.clone(), TestAudit, || {
        clock_at(0)
    })
    .await
    .unwrap();

    // A poll with the still-wrong credentials keeps the 24-hour backoff
    // instead of returning to the 120-second failure interval.
    sqlx::query("UPDATE devices SET next_poll_at = 0 WHERE id = ?")
        .bind(id)
        .execute(&fixture.inventory.store.database)
        .await
        .unwrap();
    let commit = claim_and_record(
        &queue,
        &fixture.inventory,
        id,
        clock_at(0),
        PollResult::Failed(ReadError::Authentication),
    )
    .await;
    assert!(commit.applied && !commit.verified);
    let (next_poll_at, now): (i64, i64) =
        sqlx::query_as("SELECT next_poll_at, unixepoch() FROM devices WHERE id = ?")
            .bind(id)
            .fetch_one(&fixture.inventory.store.database)
            .await
            .unwrap();
    assert!(
        now + 86_300 <= next_poll_at && next_poll_at <= now + 86_400,
        "auth failure must back off 24h, got next_poll_at {next_poll_at} vs now {now}"
    );

    // An admin rotates credentials and makes the CPE due for a poll.
    fixture
        .inventory
        .change(
            &InventoryActor::admin_for_test(),
            Change::SaveDevice(
                Some(id),
                credential_rotation_input(fixture.site, fixture.ap_id),
            ),
        )
        .await
        .unwrap();
    let next_poll_at: i64 = sqlx::query_scalar("SELECT next_poll_at FROM devices WHERE id = ?")
        .bind(id)
        .fetch_one(&fixture.inventory.store.database)
        .await
        .unwrap();
    assert_eq!(next_poll_at, 0);

    assert_eq!(
        topology_cpe(&fixture.inventory).await["peer_hint"]["system_name"],
        "roof"
    );
    // The next poll re-discovers the real identity and verifies cleanly.
    let commit = claim_and_record(
        &queue,
        &fixture.inventory,
        id,
        clock_at(180_000),
        verified_rotated_cpe_result(),
    )
    .await;
    assert!(commit.applied && commit.verified);
    assert_eq!(
        topology_cpe(&fixture.inventory).await.get("peer_hint"),
        Some(&serde_json::Value::Null)
    );
    let saved: (String, String, String, String, String) = sqlx::query_as(
        "SELECT vendor, model, verified_serial, measured_status, role FROM devices WHERE id = ?",
    )
    .bind(id)
    .fetch_one(&fixture.inventory.store.database)
    .await
    .unwrap();
    assert_eq!(
        saved,
        (
            "tachyon".into(),
            "TNA-301".into(),
            "rotated-serial".into(),
            "online".into(),
            "cpe".into()
        )
    );
}

#[tokio::test]
async fn certificate_change_after_auto_onboard_fails_closed() {
    let fixture = Fixture::new().await;
    let credential = br#"{"username":"ap-user","password":"ap-password"}"#.to_vec();
    let observed_at = jiff::Timestamp::now().as_second() - 10;
    let id = fixture
        .inventory
        .auto_onboard_cpe(fixture.input(
            &credential,
            Some(VerifiedAutoCpe {
                serial: "fixture-serial".into(),
                firmware: "1.2.3".into(),
                observed_at,
                interface_macs: vec!["02:00:00:00:00:50".into()],
            }),
        ))
        .await
        .unwrap()
        .unwrap();
    let queue = Queue::new(fixture.inventory.store.database.clone(), TestAudit, || {
        clock_at(0)
    })
    .await
    .unwrap();
    let commit = claim_and_record(
        &queue,
        &fixture.inventory,
        id,
        clock_at(0),
        PollResult::CertificateChanged(Some([9_u8; 32])),
    )
    .await;
    assert!(commit.applied && !commit.verified);
    let (pinned, pending, last_error): (Option<Vec<u8>>, Option<Vec<u8>>, Option<String>) =
        sqlx::query_as(
            "SELECT pinned_fingerprint, pending_fingerprint, last_error FROM devices WHERE id = ?",
        )
        .bind(id)
        .fetch_one(&fixture.inventory.store.database)
        .await
        .unwrap();
    // Certificate change clears the pin so the device fails closed until
    // an operator explicitly approves the pending fingerprint.
    assert!(pinned.is_none());
    assert_eq!(pending, Some(vec![9_u8; 32]));
    assert_eq!(last_error.as_deref(), Some("certificate_changed"));
}

#[tokio::test]
async fn register_macs_never_steals_a_mac_owned_by_another_device() {
    let fixture = Fixture::new().await;
    let credential = br#"{"username":"ap-user","password":"ap-password"}"#.to_vec();
    let first = fixture
        .inventory
        .auto_onboard_cpe(fixture.input(
            &credential,
            Some(VerifiedAutoCpe {
                serial: "first-serial".into(),
                firmware: "1.2.3".into(),
                observed_at: 1_800_000_000,
                interface_macs: vec!["02:00:00:00:00:50".into()],
            }),
        ))
        .await
        .unwrap()
        .unwrap();
    let mut second_input = fixture.input(
        &credential,
        Some(VerifiedAutoCpe {
            serial: "second-serial".into(),
            firmware: "1.2.3".into(),
            observed_at: 1_800_000_000,
            // The verified identity also reports the first CPE's MAC.
            interface_macs: vec!["02:00:00:00:00:50".into(), "02:00:00:00:00:51".into()],
        }),
    );
    second_input.ip = "192.0.2.51";
    second_input.mac = "02:00:00:00:00:51";
    let second = fixture
        .inventory
        .auto_onboard_cpe(second_input)
        .await
        .unwrap()
        .unwrap();
    let owners: Vec<i64> = sqlx::query_scalar(
        "SELECT device_id FROM device_radio_macs WHERE mac = '02:00:00:00:00:50'",
    )
    .fetch_all(&fixture.inventory.store.database)
    .await
    .unwrap();
    assert_eq!(owners, vec![first]);
    let second_macs: Vec<String> =
        sqlx::query_scalar("SELECT mac FROM device_radio_macs WHERE device_id = ? ORDER BY mac")
            .bind(second)
            .fetch_all(&fixture.inventory.store.database)
            .await
            .unwrap();
    assert_eq!(second_macs, vec!["02:00:00:00:00:51".to_string()]);
}

#[tokio::test]
async fn all_zero_placeholder_macs_are_not_registered() {
    assert!(!is_usable_radio_mac(""));
    assert!(!is_usable_radio_mac("00:00:00:00:00:00"));
    assert!(!is_usable_radio_mac("00-00-00-00-00-00"));
    assert!(!is_usable_radio_mac("000000000000"));
    assert!(is_usable_radio_mac("02:00:00:00:00:50"));
    let fixture = Fixture::new().await;
    let credential = br#"{"username":"ap-user","password":"ap-password"}"#.to_vec();
    let id = fixture
        .inventory
        .auto_onboard_cpe(fixture.input(
            &credential,
            Some(VerifiedAutoCpe {
                serial: "zero-mac-serial".into(),
                firmware: "1.2.3".into(),
                observed_at: 1_800_000_000,
                interface_macs: vec![
                    "00:00:00:00:00:00".into(),
                    "00-00-00-00-00-00".into(),
                    "02:00:00:00:00:50".into(),
                ],
            }),
        ))
        .await
        .unwrap()
        .unwrap();
    let macs: Vec<String> =
        sqlx::query_scalar("SELECT mac FROM device_radio_macs WHERE device_id = ? ORDER BY mac")
            .bind(id)
            .fetch_all(&fixture.inventory.store.database)
            .await
            .unwrap();
    assert_eq!(macs, vec!["02:00:00:00:00:50".to_string()]);
    let zeros: i64 =
        sqlx::query_scalar("SELECT count(*) FROM device_radio_macs WHERE mac IN (?, ?, ?)")
            .bind("00:00:00:00:00:00")
            .bind("00-00-00-00-00-00")
            .bind("000000000000")
            .fetch_one(&fixture.inventory.store.database)
            .await
            .unwrap();
    assert_eq!(zeros, 0);
}
