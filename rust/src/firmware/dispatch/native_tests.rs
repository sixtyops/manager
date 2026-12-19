use std::{
    process::{Child, Command, Stdio},
    time::Duration,
};

use sha2::{Digest, Sha256};
use tokio::time::{Instant, sleep};

use crate::read_contract::Role;

use super::{
    activate::activate_attempt, driver::gate_tests::fixture, stage::stage_attempt,
    vendor::Protocol, *,
};

pub(super) struct Radio(Child);

impl Drop for Radio {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

#[derive(Clone, Copy)]
enum Vendor {
    Wave(&'static str),
    Cambium(&'static str, &'static str),
}

impl Vendor {
    fn facts(
        self,
    ) -> (
        &'static str,
        &'static str,
        &'static str,
        &'static str,
        &'static str,
        Protocol,
    ) {
        match self {
            Self::Wave(starting) => (
                "ubiquiti",
                "Wave-Nano",
                starting,
                "4.1.3-RC2",
                "fake-wave-serial",
                Protocol::Wave,
            ),
            Self::Cambium(start, target) => (
                "cambium",
                "ePMP AC",
                start,
                target,
                "fake-epmp-serial",
                Protocol::Cambium(crate::cambium::firmware::protocol_path(start).unwrap()),
            ),
        }
    }
}

pub(super) async fn start_radio(
    directory: &std::path::Path,
    args: [&str; 4],
) -> (Radio, SocketAddr, Fingerprint) {
    let mut radio = Radio(
        Command::new("python3")
            .current_dir(concat!(env!("CARGO_MANIFEST_DIR"), "/.."))
            .args(["-Bm", "acceptance.fakes.firmware_socket"])
            .args(args)
            .arg(directory)
            .stdin(Stdio::null())
            .spawn()
            .unwrap(),
    );
    let deadline = Instant::now() + Duration::from_secs(12);
    loop {
        if let Ok(bytes) = tokio::fs::read(directory.join("ready")).await
            && let Ok(ready) = serde_json::from_slice::<(SocketAddr, Fingerprint)>(&bytes)
        {
            return (radio, ready.0, ready.1);
        }
        assert!(Instant::now() < deadline && radio.0.try_wait().unwrap().is_none());
        sleep(Duration::from_millis(10)).await;
    }
}

async fn attempt(vendor: Vendor, fault: &str, stopped: bool) -> (Attempt, Vec<String>, usize) {
    let (vendor, model, starting, target, serial, protocol) = vendor.facts();
    let data = tempfile::tempdir().unwrap();
    let (_radio, address, pin) = start_radio(data.path(), [vendor, starting, target, fault]).await;
    let (database, mut gate, _) = fixture().await;
    let now = Timestamp::now().as_millisecond();
    gate.start_utc_ms = Some(now - 1_000);
    gate.cutoff_utc_ms = Some(now + 60_000);
    sqlx::query("UPDATE firmware_rollouts SET start_utc_ms=?,cutoff_utc_ms=? WHERE id=7")
        .bind(gate.start_utc_ms)
        .bind(gate.cutoff_utc_ms)
        .execute(&database)
        .await
        .unwrap();
    let filename = format!("{}-{target}.bin", super::family_for(vendor, model));
    let image = if vendor == "ubiquiti" {
        "wave-image".into()
    } else {
        format!("fake-ePMP-{target}")
    };
    let digest = super::super::hex_digest(Sha256::new_with_prefix(image.as_bytes()));
    let path = data.path().join("image");
    tokio::fs::write(&path, &image).await.unwrap();
    sqlx::query("INSERT INTO firmware_artifacts(sha256,filename,size) VALUES (?,?,?)")
        .bind(&digest)
        .bind(&filename)
        .bind(i64::try_from(image.len()).unwrap())
        .execute(&database)
        .await
        .unwrap();
    sqlx::query("INSERT INTO firmware_approvals(sha256,vendor,model,running_version,target_version) VALUES (?,?,?,?,?)")
        .bind(&digest).bind(vendor).bind(model).bind(starting).bind(target).execute(&database).await.unwrap();
    sqlx::query("INSERT INTO firmware_attempts(id,device_id,artifact_sha256,model,starting_version,target_version,state,grant_id)
        VALUES (1,1,?,?,?,?,'eligible',?)")
        .bind(&digest).bind(model).bind(starting).bind(target).bind(gate.grant_id).execute(&database).await.unwrap();
    let dispatch = Dispatch {
        protocol,
        database: database.clone(),
        filename,
        gate,
        context: Context {
            address,
            pin,
            vendor: vendor.into(),
            expected: ExpectedIdentity {
                model: model.into(),
                role: Role::Cpe,
                verified_serial: Some(serial.into()),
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
        health_timing: health::Timing::PRODUCTION,
    };
    let (fresh, _) = dispatch.context.read_vendor(DEVICE_TIMEOUT).await.unwrap();
    let snapshot = dispatch.context.snapshot().await.unwrap();
    assert!(!snapshot.is_empty());
    if stopped {
        sqlx::query("UPDATE config_stop SET stopped_at=unixepoch(),actor='fixture',reason='test stop' WHERE singleton=1")
            .execute(&database)
            .await
            .unwrap();
    }
    let mut attempt = Attempt::load(&database, 1).await.unwrap();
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
    let (writes, logouts, _): (Vec<String>, usize, Vec<String>) =
        serde_json::from_slice(&state).unwrap();
    (Attempt::load(&database, 1).await.unwrap(), writes, logouts)
}

#[tokio::test]
async fn wave_uploads_once_reboots_and_verifies_running_version() {
    let (attempt, writes, _) = attempt(Vendor::Wave("3.4.4"), "rc_spelling", false).await;
    assert_eq!(attempt.state, AttemptState::Succeeded);
    assert_eq!(
        writes,
        [
            "POST /api/v1.0/system/upgrade/direct",
            "POST /api/v1.0/system/reboot"
        ]
    );
}

#[tokio::test]
async fn wave_stages_after_reading_system_cfg() {
    let (attempt, writes, _) = attempt(Vendor::Wave("4.1.0"), "system_cfg", false).await;
    assert_eq!(attempt.state, AttemptState::Succeeded);
    assert_eq!(writes.len(), 2);
}

#[tokio::test]
async fn wave_stages_when_upgrade_status_returns_not_found() {
    let (attempt, writes, _) = attempt(Vendor::Wave("4.1.0"), "no_upgrade", false).await;
    assert_eq!(attempt.state, AttemptState::Succeeded);
    assert_eq!(writes.len(), 2);
}

#[tokio::test]
async fn wave_never_uploads_over_an_active_or_ambiguous_upgrade() {
    for fault in ["active_upgrade", "ambiguous_upgrade"] {
        let (attempt, writes, _) = attempt(Vendor::Wave("4.1.0"), fault, false).await;
        assert_eq!(attempt.state, AttemptState::Failed);
        assert_eq!(attempt.outcome.as_deref(), Some("stage_failed"));
        assert_eq!(writes, Vec::<String>::new());
    }
}

#[tokio::test]
async fn wave_upload_rejection_never_retries_or_reboots() {
    let (attempt, writes, _) = attempt(Vendor::Wave("4.1.0"), "upload_rejected", false).await;
    assert_eq!(attempt.state, AttemptState::Held);
    assert_eq!(writes, ["POST /api/v1.0/system/upgrade/direct"]);
}

#[tokio::test]
async fn wave_4_x_accepts_an_rc_on_a_newer_release() {
    let (attempt, writes, _) = attempt(Vendor::Wave("4.1.0"), "rc_spelling", false).await;
    assert_eq!(attempt.state, AttemptState::Succeeded);
    assert_eq!(writes.len(), 2);
}

#[tokio::test]
async fn cambium_uses_legacy_upload_with_sta_suffix_and_web_ui_logout() {
    let (attempt, writes, logouts) = attempt(
        Vendor::Cambium("4.6.2STA", "4.8.0"),
        "reboot_session_limit",
        false,
    )
    .await;
    assert_eq!(attempt.state, AttemptState::Succeeded);
    assert_eq!(writes, ["local_upload_image", "reboot"]);
    assert!(logouts >= 5);
}

#[tokio::test]
async fn cambium_modern_upload_has_a_separate_trigger() {
    let (attempt, writes, logouts) = attempt(
        Vendor::Cambium("5.12.0-beta1", "5.12.0-beta2"),
        "none",
        false,
    )
    .await;
    assert_eq!(attempt.state, AttemptState::Succeeded);
    assert_eq!(
        writes,
        ["upload_sw_image_local", "upgrade_sw_image_local", "reboot"]
    );
    assert!(logouts >= 5);
}

#[tokio::test]
async fn wave_mismatched_staged_image_holds_before_reboot() {
    let (attempt, writes, _) = attempt(Vendor::Wave("3.4.4"), "wrong_target", false).await;
    assert_eq!(attempt.state, AttemptState::Held);
    assert_eq!(writes, ["POST /api/v1.0/system/upgrade/direct"]);
}

#[tokio::test]
async fn cambium_bank_mismatch_holds_after_reboot() {
    let (attempt, writes, _) = attempt(
        Vendor::Cambium("5.11.1", "5.12.0-beta2"),
        "wrong_inactive",
        false,
    )
    .await;
    assert_eq!(attempt.state, AttemptState::Held);
    assert_eq!(attempt.outcome.as_deref(), Some("version_unreadable"));
    assert_eq!(
        writes,
        ["upload_sw_image_local", "upgrade_sw_image_local", "reboot"]
    );
}

#[tokio::test]
async fn stop_refuses_both_native_firmware_uploads() {
    for vendor in [Vendor::Wave("3.4.4"), Vendor::Cambium("4.6.2STA", "4.8.0")] {
        let (attempt, writes, _) = attempt(vendor, "none", true).await;
        assert_eq!(attempt.state, AttemptState::Failed);
        assert_eq!(writes, Vec::<String>::new());
    }
}

#[tokio::test]
async fn cambium_verifies_a_zero_patch_when_the_radio_omits_it() {
    let (attempt, writes, _) = attempt(
        Vendor::Cambium("4.7.1", "4.8.0"),
        "short_running_version",
        false,
    )
    .await;
    assert_eq!(attempt.state, AttemptState::Succeeded);
    assert_eq!(writes, ["local_upload_image", "reboot"]);
}

#[tokio::test]
async fn cambium_stepping_stones_use_the_running_versions_protocol() {
    for (starting, target) in [
        ("4.8", "5.4.0"),
        ("5.4.0", "5.10.4"),
        ("5.10.4", "5.12.0-beta2"),
    ] {
        let (attempt, writes, _) = attempt(Vendor::Cambium(starting, target), "none", false).await;
        assert_eq!(
            attempt.state,
            AttemptState::Succeeded,
            "{starting} to {target}"
        );
        assert_eq!(writes, ["local_upload_image", "reboot"]);
    }
}

#[tokio::test]
async fn cambium_certificate_change_holds_after_flash() {
    let (attempt, writes, logouts) =
        attempt(Vendor::Cambium("4.8.0", "5.4.0"), "rotate_pin", false).await;
    assert_eq!(attempt.state, AttemptState::Held);
    assert_eq!(attempt.outcome.as_deref(), Some("reconnect_failed"));
    assert_eq!(writes, ["local_upload_image", "reboot"]);
    assert_eq!(logouts, 4);
}
