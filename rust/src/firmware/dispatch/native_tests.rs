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

struct Radio(Child);

impl Drop for Radio {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

#[derive(Clone, Copy)]
enum Vendor {
    Wave,
    LegacyCambium,
    ModernCambium,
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
            Self::Wave => (
                "ubiquiti",
                "Wave-Nano",
                "2.3.4",
                "2.4.0",
                "fake-wave-serial",
                Protocol::Wave,
            ),
            Self::LegacyCambium => (
                "cambium",
                "ePMP AC",
                "4.6.2STA",
                "5.11.1",
                "fake-epmp-serial",
                Protocol::Cambium(crate::cambium::firmware::fixture_proof(true)),
            ),
            Self::ModernCambium => (
                "cambium",
                "ePMP AC",
                "5.11.1",
                "5.11.2",
                "fake-epmp-serial",
                Protocol::Cambium(crate::cambium::firmware::fixture_proof(false)),
            ),
        }
    }
}

async fn start_radio(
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
    let (writes, logouts) = serde_json::from_slice(&state).unwrap();
    (Attempt::load(&database, 1).await.unwrap(), writes, logouts)
}

#[tokio::test]
async fn wave_uploads_once_reboots_and_verifies_running_version() {
    let (attempt, writes, _) = attempt(Vendor::Wave, "none", false).await;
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
async fn cambium_uses_legacy_upload_with_sta_suffix_and_web_ui_logout() {
    let (attempt, writes, logouts) = attempt(Vendor::LegacyCambium, "none", false).await;
    assert_eq!(attempt.state, AttemptState::Succeeded);
    assert_eq!(writes, ["local_upload_image", "reboot"]);
    assert!(logouts >= 5);
}

#[tokio::test]
async fn cambium_modern_upload_has_a_separate_trigger() {
    let (attempt, writes, logouts) = attempt(Vendor::ModernCambium, "none", false).await;
    assert_eq!(attempt.state, AttemptState::Succeeded);
    assert_eq!(
        writes,
        ["upload_sw_image_local", "upgrade_sw_image_local", "reboot"]
    );
    assert!(logouts >= 5);
}

#[tokio::test]
async fn wave_mismatched_staged_image_holds_before_reboot() {
    let (attempt, writes, _) = attempt(Vendor::Wave, "wrong_target", false).await;
    assert_eq!(attempt.state, AttemptState::Held);
    assert_eq!(writes, ["POST /api/v1.0/system/upgrade/direct"]);
}

#[tokio::test]
async fn cambium_bank_mismatch_holds_after_reboot() {
    let (attempt, writes, _) = attempt(Vendor::ModernCambium, "wrong_inactive", false).await;
    assert_eq!(attempt.state, AttemptState::Held);
    assert_eq!(attempt.outcome.as_deref(), Some("version_unreadable"));
    assert_eq!(
        writes,
        ["upload_sw_image_local", "upgrade_sw_image_local", "reboot"]
    );
}

#[tokio::test]
async fn stop_refuses_both_native_firmware_uploads() {
    for vendor in [Vendor::Wave, Vendor::LegacyCambium] {
        let (attempt, writes, _) = attempt(vendor, "none", true).await;
        assert_eq!(attempt.state, AttemptState::Failed);
        assert_eq!(writes, Vec::<String>::new());
    }
}
