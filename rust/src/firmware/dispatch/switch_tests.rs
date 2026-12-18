//! TNS-100 switch firmware dispatch against a fake HTTPS switch.

use std::time::Duration;

use sha2::{Digest, Sha256};

use crate::read_contract::{ReadOutcome, Role};

use super::{
    activate::activate_attempt, driver::gate_tests::fixture, native_tests::start_radio,
    preupdate::Snapshot, stage::stage_attempt, vendor::Protocol, *,
};

const STARTING: &str = "1.12.8.54729";
const TARGET: &str = "1.12.9.54736";
const IMAGE: &str = "tns-1.12.9-r54736-20260626-tns-100-squashfs-sysupgrade.bin";
const MODEL: &str = "TNS-100";
const FAST: health::Timing = health::Timing {
    window: Duration::from_secs(3),
    traffic: Duration::from_millis(50),
    retry: Duration::from_millis(50),
};

struct Run {
    attempt: Attempt,
    database: sqlx::SqlitePool,
    writes: Vec<String>,
    reads: Vec<String>,
}

async fn run(fault: &str) -> Run {
    let data = tempfile::tempdir().unwrap();
    let (_switch, address, pin) =
        start_radio(data.path(), ["tachyon", STARTING, TARGET, fault]).await;
    let (database, mut gate, _) = fixture().await;
    let now = Timestamp::now().as_millisecond();
    gate.start_utc_ms = Some(now - 1_000);
    gate.cutoff_utc_ms = Some(now + 120_000);
    sqlx::query("UPDATE firmware_rollouts SET start_utc_ms=?,cutoff_utc_ms=? WHERE id=7")
        .bind(gate.start_utc_ms)
        .bind(gate.cutoff_utc_ms)
        .execute(&database)
        .await
        .unwrap();
    let image = b"fake-tns-100-image";
    let digest = super::super::hex_digest(Sha256::new_with_prefix(image));
    let path = data.path().join("image");
    tokio::fs::write(&path, image).await.unwrap();
    sqlx::query("INSERT INTO firmware_artifacts(sha256,filename,size) VALUES (?,?,?)")
        .bind(&digest)
        .bind(IMAGE)
        .bind(i64::try_from(image.len()).unwrap())
        .execute(&database)
        .await
        .unwrap();
    sqlx::query("INSERT INTO firmware_approvals(sha256,vendor,model,running_version,target_version) VALUES (?,'tachyon',?,?,?)")
        .bind(&digest).bind(MODEL).bind(STARTING).bind(TARGET).execute(&database).await.unwrap();
    sqlx::query("INSERT INTO firmware_attempts(id,device_id,artifact_sha256,model,starting_version,target_version,state,grant_id)
        VALUES (1,1,?,?,?,?,'eligible',?)")
        .bind(&digest).bind(MODEL).bind(STARTING).bind(TARGET).bind(gate.grant_id).execute(&database).await.unwrap();
    let mut dispatch = Dispatch {
        protocol: Protocol::Tachyon,
        database: database.clone(),
        filename: IMAGE.into(),
        gate,
        context: Context {
            address,
            pin,
            vendor: "tachyon".into(),
            expected: ExpectedIdentity {
                model: MODEL.into(),
                role: Role::Switch,
                verified_serial: Some("fake-tns-serial".into()),
            },
            secret: DeviceSecret {
                username: Zeroizing::new("admin".into()),
                password: Zeroizing::new("fake".into()),
            },
            secret_id: String::new(),
            secret_version: 1,
        },
        stage_started: AtomicBool::new(false),
        pre_update_uptime: Mutex::new(None),
        reconnect_trust: Mutex::default(),
        health: None,
        health_timing: FAST,
    };
    let (fresh, _) = dispatch.context.read_vendor(DEVICE_TIMEOUT).await.unwrap();
    let ReadOutcome::Verified { identity, .. } = &fresh else {
        panic!("switch read is not verified");
    };
    assert_eq!(
        (identity.role, identity.firmware.as_str()),
        (Role::Switch, STARTING)
    );
    // No config export: the switch has no supported config backup.
    let (_, snapshot) = Snapshot::capture(&dispatch.context, Protocol::Tachyon)
        .await
        .unwrap();
    assert!(matches!(snapshot, Snapshot::NoConfig));
    let mut attempt = Attempt::load(&database, 1).await.unwrap();
    // The production order: baseline first, then staging. Staging runs even
    // after a baseline hold to prove the held attempt sends no write.
    let _ = dispatch
        .capture_health_baseline(&mut attempt, Ok(Vec::new()))
        .await
        .unwrap();
    if stage_attempt(
        &database,
        &mut attempt,
        Some(&fresh),
        Timestamp::now(),
        &path,
        4096,
        &dispatch,
    )
    .await
    .is_ok()
    {
        let _ = activate_attempt(&database, &mut attempt, Timestamp::now(), &dispatch).await;
    }
    let state = tokio::fs::read(data.path().join("state")).await.unwrap();
    let (writes, _, reads): (Vec<String>, usize, Vec<String>) =
        serde_json::from_slice(&state).unwrap();
    Run {
        attempt: Attempt::load(&database, 1).await.unwrap(),
        database,
        writes,
        reads,
    }
}

fn one_flash() -> [String; 2] {
    [
        format!("PUT /cgi.lua/update {IMAGE}"),
        "POST /cgi.lua/update".into(),
    ]
}

/// After the first target read, a new login reads the target again.
fn two_fresh_target_reads(reads: &[String]) -> bool {
    let target = format!("system {TARGET}");
    reads
        .iter()
        .position(|read| *read == target)
        .is_some_and(|first| {
            let tail = &reads[first + 1..];
            tail.iter().any(|read| read == "login") && tail.last() == Some(&target)
        })
}

#[tokio::test]
async fn switch_stages_flashes_once_and_verifies_with_two_fresh_reads() {
    let run = run("none").await;
    assert_eq!(run.attempt.state, AttemptState::Succeeded);
    assert_eq!(run.writes, one_flash());
    assert!(two_fresh_target_reads(&run.reads), "{:?}", run.reads);
}

#[tokio::test]
async fn quiet_switch_reboot_passes_on_exact_target_without_uptime() {
    let run = run("quiet").await;
    assert_eq!(run.attempt.state, AttemptState::Succeeded);
    assert_eq!(run.writes, one_flash());
    assert!(two_fresh_target_reads(&run.reads), "{:?}", run.reads);
}

#[tokio::test]
async fn switch_lost_stage_reply_reads_bootbank_before_flash() {
    let run = run("stage_lost_reply").await;
    assert_eq!(run.attempt.state, AttemptState::Succeeded);
    assert_eq!(run.writes, one_flash());
    assert!(run.reads.iter().any(|read| read == "bootbank"));
    assert!(two_fresh_target_reads(&run.reads), "{:?}", run.reads);
}

#[tokio::test]
async fn switch_lost_flash_reply_holds_without_a_second_flash() {
    let run = run("lost_reply").await;
    assert_eq!(run.attempt.state, AttemptState::Held);
    assert_eq!(run.attempt.outcome.as_deref(), Some("activate_reply_lost"));
    assert_eq!(run.writes, one_flash());
}

#[tokio::test]
async fn switch_serial_change_after_flash_holds() {
    let run = run("wrong_serial").await;
    assert_eq!(run.attempt.state, AttemptState::Held);
    assert_eq!(run.attempt.outcome.as_deref(), Some("reconnect_failed"));
    assert_eq!(run.writes, one_flash());
}

#[tokio::test]
async fn switch_second_read_on_old_version_holds() {
    let run = run("flap").await;
    assert_eq!(run.attempt.state, AttemptState::Held);
    assert_eq!(run.attempt.outcome.as_deref(), Some("version_mismatch"));
    assert_eq!(run.writes, one_flash());
}

#[tokio::test]
async fn switch_that_never_runs_the_target_holds_at_timeout() {
    let run = run("stuck").await;
    assert_eq!(run.attempt.state, AttemptState::Held);
    assert_eq!(run.attempt.outcome.as_deref(), Some("reconnect_failed"));
    assert_eq!(run.writes, one_flash());
    assert!(
        !run.reads
            .iter()
            .any(|read| *read == format!("system {TARGET}"))
    );
}

async fn audit_detail(database: &sqlx::SqlitePool, action: &str) -> serde_json::Value {
    let detail: String = sqlx::query_scalar(
        "SELECT detail_json FROM audit_events WHERE action=? ORDER BY id DESC LIMIT 1",
    )
    .bind(action)
    .fetch_one(database)
    .await
    .unwrap();
    serde_json::from_str(&detail).unwrap()
}

#[tokio::test]
async fn switch_without_port_baseline_holds_with_zero_writes() {
    let run = run("no_ports").await;
    assert_eq!(run.attempt.state, AttemptState::Held);
    assert_eq!(
        run.attempt.outcome.as_deref(),
        Some("switch_baseline_unavailable")
    );
    assert!(run.writes.is_empty(), "{:?}", run.writes);
}

#[tokio::test]
async fn switch_baseline_records_linked_ports() {
    let run = run("none").await;
    assert_eq!(run.attempt.state, AttemptState::Succeeded);
    let detail = audit_detail(&run.database, "firmware.attempt.health_baseline").await;
    assert_eq!(
        detail["ports_up"],
        serde_json::json!(["eth0", "eth1", "eth2", "eth3"])
    );
}

#[tokio::test]
async fn switch_port_without_link_after_reboot_holds() {
    let run = run("port_down").await;
    assert_eq!(run.attempt.state, AttemptState::Held);
    assert_eq!(
        run.attempt.outcome.as_deref(),
        Some("switch_port_link_failed")
    );
    assert_eq!(run.writes, one_flash());
    let detail = audit_detail(&run.database, "firmware.attempt.switch_port_link_failed").await;
    assert_eq!(detail["down_ports"], serde_json::json!(["eth1"]));
}

#[tokio::test]
async fn switch_without_bidirectional_traffic_holds() {
    for fault in ["idle", "rx_only"] {
        let run = run(fault).await;
        assert_eq!(run.attempt.state, AttemptState::Held, "{fault}");
        assert_eq!(
            run.attempt.outcome.as_deref(),
            Some("switch_traffic_failed"),
            "{fault}"
        );
        assert_eq!(run.writes, one_flash(), "{fault}");
    }
}
