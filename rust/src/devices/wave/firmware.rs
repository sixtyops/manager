//! Wave firmware activation and running-build verification (B7c, #1068).
//!
//! States (mirrors the B7a attempt record in `firmware/attempt.rs`):
//! `staged -> activating -> rebooting -> reconnecting -> verifying ->
//! succeeded | held`. This module owns only the vendor rollout logic:
//! parsing the direct upgrade/status API, deciding the next step, and
//! confirming the approved build by authenticated read-back of
//! `GET /api/v1.0/device` (`identification.firmwareVersion`).
//! Upload staging (B7a 2b) and the generic activation engine (B7a 3)
//! drive it through [`Link`]; discard, upload, and reboot are separate
//! writes the engine must route through B5c with separate intents.
//!
//! Write boundaries and failure rules:
//! - `finished`, a disconnect, and a stale running version are never
//!   proof of activation. Only an exact approved-version read-back
//!   after reboot verifies.
//! - A lost write reply is recovered by reading upgrade status and
//!   running version before any retry; never re-upload blindly.
//! - Incompatible image and unconfirmed activation within the
//!   reconnect deadline both hold the attempt.
//! - Inactive partition and rollback stay `Unknown` until bench
//!   evidence supports them; nothing here claims them.
//! - Any model/firmware combination without bench evidence fails
//!   closed ([`BENCH_EVIDENCE`] is empty until proof exists).

use std::time::Duration;

use serde::Deserialize;
use serde_json::Value;
use sha2::{Digest, Sha256};
use thiserror::Error;
use tokio::time::{sleep, timeout};

pub const UPLOAD_BUDGET: Duration = Duration::from_secs(180);
pub const STATUS_BUDGET: Duration = Duration::from_secs(300);
pub const RECONNECT_BUDGET: Duration = Duration::from_secs(600);
pub const POLL_INTERVAL: Duration = Duration::from_secs(5);

/// Bench evidence for one exact model + image + target combination.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BenchEvidence {
    pub model: &'static str,
    pub starting_version: &'static str,
    pub sha256: &'static str,
    pub target_version: &'static str,
}

/// No Wave combination has bench evidence yet, so all fail closed.
pub const BENCH_EVIDENCE: &[BenchEvidence] = &[];

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Unknown {
    Unknown,
}
pub const INACTIVE_PARTITION: Unknown = Unknown::Unknown;
pub const ROLLBACK: Unknown = Unknown::Unknown;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HoldReason {
    NoBenchEvidence,
    ModelMismatch,
    TargetMismatch,
    ImageDigestMismatch,
    IncompatibleImage,
    UpgradeFailed(String),
    UnexpectedVersion(String),
    UnconfirmedAfterDeadline,
    UnknownStatus(String),
    UnreadableRunningVersion,
}

#[derive(Debug, Error, PartialEq, Eq)]
pub enum LinkError {
    #[error("write reply lost")]
    LostReply,
    #[error("transport")]
    Transport,
    #[error("session expired")]
    SessionExpired,
    #[error("running version is unreadable")]
    UnreadableVersion,
}

/// Direct upgrade/status API, driven by the B7a engine over B5c writes.
pub trait Link {
    fn discard(&mut self) -> impl Future<Output = Result<(), LinkError>> + Send;
    fn upload(
        &mut self,
        image: &[u8],
    ) -> impl Future<Output = Result<UpgradeStatus, LinkError>> + Send;
    fn status(&mut self) -> impl Future<Output = Result<UpgradeStatus, LinkError>> + Send;
    fn reboot(&mut self) -> impl Future<Output = Result<(), LinkError>> + Send;
    /// Authenticated `GET /api/v1.0/device` read-back of the running build.
    fn running_version(&mut self) -> impl Future<Output = Result<String, LinkError>> + Send;
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum UpgradeStatus {
    Idle,
    InProgress { percent: Option<u8> },
    Finished { version: Option<String> },
    Failed { reason: String },
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct StatusWire {
    status: Option<String>,
    #[serde(default)]
    progress_percent: Option<u8>,
    #[serde(default)]
    failure_reason: Option<String>,
    #[serde(default)]
    metadata: Option<MetaWire>,
}
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct MetaWire {
    #[serde(default)]
    version: Option<String>,
}

impl UpgradeStatus {
    /// # Errors
    /// Returns a hold reason when the status cannot be read.
    pub fn parse(body: &[u8]) -> Result<Self, HoldReason> {
        if body.iter().find(|byte| !byte.is_ascii_whitespace()) != Some(&b'{') {
            return Err(HoldReason::UnknownStatus("unparseable".into()));
        }
        let wire: StatusWire = serde_json::from_slice(body)
            .map_err(|_| HoldReason::UnknownStatus("unparseable".into()))?;
        Ok(match wire.status.as_deref().unwrap_or_default() {
            "idle" | "none" | "" => {
                if wire.progress_percent.is_some_and(|percent| percent > 0)
                    || wire
                        .metadata
                        .and_then(|metadata| metadata.version)
                        .is_some_and(|version| !version.is_empty())
                    || wire.failure_reason.is_some_and(|reason| !reason.is_empty())
                {
                    return Err(HoldReason::UnknownStatus("inconsistent idle".into()));
                }
                Self::Idle
            }
            "in_progress" | "running" | "uploading" => Self::InProgress {
                percent: wire.progress_percent,
            },
            "finished" => Self::Finished {
                version: wire.metadata.and_then(|m| m.version),
            },
            "failed" => Self::Failed {
                reason: wire.failure_reason.unwrap_or_else(|| "unknown".into()),
            },
            _ => return Err(HoldReason::UnknownStatus("unexpected".into())),
        })
    }
    fn failed_reason(&self) -> Option<&str> {
        match self {
            Self::Failed { reason } => Some(reason),
            _ => None,
        }
    }
    fn finished_version(&self) -> Option<&str> {
        match self {
            Self::Finished { version } => version.as_deref(),
            _ => None,
        }
    }
}

/// Exact `identification.firmwareVersion` from a device read-back body.
///
/// # Errors
/// Returns an error when the response does not report a running version.
pub fn running_version_of(body: &[u8]) -> Result<String, LinkError> {
    let value: Value = serde_json::from_slice(body).map_err(|_| LinkError::UnreadableVersion)?;
    let version = value
        .get("identification")
        .ok_or(LinkError::UnreadableVersion)?
        .get("firmwareVersion")
        .and_then(Value::as_str)
        .filter(|version| !version.trim().is_empty())
        .ok_or(LinkError::UnreadableVersion)?;
    Ok(version.to_owned())
}

fn image_matches_digest(image: &[u8], expected: &str) -> bool {
    let digest = Sha256::digest(image);
    let mut actual = String::with_capacity(64);
    for byte in digest {
        use std::fmt::Write as _;
        let _ = write!(actual, "{byte:02x}");
    }
    actual.eq_ignore_ascii_case(expected)
}

/// B7a attempt state this rollout maps to (integrator wires 1:1).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NextState {
    Staged,
    Activating,
    Rebooting,
    Reconnecting,
    Verifying,
    Succeeded,
    Held,
}
impl NextState {
    #[must_use]
    pub fn attempt_str(self) -> &'static str {
        match self {
            Self::Staged => "staged",
            Self::Activating => "activating",
            Self::Rebooting => "rebooting",
            Self::Reconnecting => "reconnecting",
            Self::Verifying => "verifying",
            Self::Succeeded => "succeeded",
            Self::Held => "held",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Step {
    Discard(NextState),
    Upload(NextState),
    PollStatus(NextState),
    Reboot(NextState),
    PollRunning(NextState),
    RefreshAuthThenRead,
    Verified(NextState),
    Held(HoldReason),
}

/// Approved tuple checked against bench evidence and the running build.
#[allow(clippy::struct_field_names)] // Field names match the firmware approval record.
pub struct Target<'a> {
    pub model: &'a str,
    pub sha256: &'a str,
    pub target_version: &'a str,
    pub starting_version: &'a str,
}

/// # Errors
/// Returns a hold reason when the exact firmware combination lacks proof.
pub fn check_evidence(evidence: &[BenchEvidence], t: &Target<'_>) -> Result<(), HoldReason> {
    let hit = evidence.iter().any(|e| {
        e.model == t.model
            && e.sha256 == t.sha256
            && e.starting_version == t.starting_version
            && e.target_version == t.target_version
    });
    if hit {
        Ok(())
    } else {
        Err(HoldReason::NoBenchEvidence)
    }
}

fn hold_failed(status: &UpgradeStatus) -> Option<HoldReason> {
    status.failed_reason().map(|reason| {
        if reason == "FIRMWARE_INCOMPATIBLE" {
            HoldReason::IncompatibleImage
        } else {
            HoldReason::UpgradeFailed(reason.to_owned())
        }
    })
}

/// After a direct-upload reply: `finished` only means staged on-device.
#[must_use]
pub fn after_upload(status: &UpgradeStatus, t: &Target<'_>) -> Step {
    if let Some(reason) = hold_failed(status) {
        return Step::Held(reason);
    }
    match status.finished_version() {
        Some(v) if v != t.target_version => Step::Held(HoldReason::TargetMismatch),
        Some(_) => Step::Reboot(NextState::Rebooting),
        None => match status {
            UpgradeStatus::Finished { .. } => Step::Reboot(NextState::Rebooting),
            UpgradeStatus::InProgress { .. } => Step::PollStatus(NextState::Activating),
            UpgradeStatus::Idle => {
                Step::Held(HoldReason::UnknownStatus("idle after upload".into()))
            }
            UpgradeStatus::Failed { .. } => {
                Step::Held(HoldReason::UnknownStatus("failed status".into()))
            }
        },
    }
}

/// Poll status until finished, then reboot (never verify from status).
#[must_use]
pub fn after_status(status: &UpgradeStatus, t: &Target<'_>) -> Step {
    if let Some(reason) = hold_failed(status) {
        return Step::Held(reason);
    }
    match status {
        UpgradeStatus::Finished { .. } => after_upload(status, t),
        UpgradeStatus::Idle | UpgradeStatus::InProgress { .. } => {
            Step::PollStatus(NextState::Activating)
        }
        UpgradeStatus::Failed { reason } => {
            if reason == "FIRMWARE_INCOMPATIBLE" {
                Step::Held(HoldReason::IncompatibleImage)
            } else {
                Step::Held(HoldReason::UpgradeFailed(reason.clone()))
            }
        }
    }
}

/// Verify only on the exact approved build; stale stays pending in budget.
#[must_use]
pub fn after_reconnect_read(running: &str, t: &Target<'_>, within_deadline: bool) -> Step {
    if running == t.target_version {
        Step::Verified(NextState::Succeeded)
    } else if running == t.starting_version || running.trim().is_empty() {
        if within_deadline {
            Step::PollRunning(NextState::Verifying)
        } else {
            Step::Held(HoldReason::UnconfirmedAfterDeadline)
        }
    } else {
        Step::Held(HoldReason::UnexpectedVersion(running.to_owned()))
    }
}

/// Lost write reply: read status/version first, never retry blind.
#[must_use]
pub fn recover_after_lost_write(status: &UpgradeStatus, running: &str, t: &Target<'_>) -> Step {
    if running == t.target_version {
        return Step::Verified(NextState::Succeeded);
    }
    after_status(status, t)
}

#[must_use]
pub fn on_write_error(error: &LinkError) -> Step {
    match error {
        LinkError::LostReply | LinkError::Transport => Step::PollStatus(NextState::Activating),
        LinkError::SessionExpired => Step::RefreshAuthThenRead,
        LinkError::UnreadableVersion => Step::Held(HoldReason::UnreadableRunningVersion),
    }
}

async fn bounded_upload<L: Link>(
    link: &mut L,
    image: &[u8],
    budget: Duration,
) -> Option<Result<UpgradeStatus, LinkError>> {
    timeout(budget, link.upload(image)).await.ok()
}

async fn bounded_status<L: Link>(
    link: &mut L,
    budget: Duration,
) -> Option<Result<UpgradeStatus, LinkError>> {
    timeout(budget, link.status()).await.ok()
}

/// Bounded reconnect poll: stale reads stay pending until the deadline,
/// then hold. Disconnects (`Err`) are pending, never proof.
pub async fn poll_until_verified<L: Link>(
    link: &mut L,
    t: &Target<'_>,
    mut within_deadline: impl FnMut() -> bool,
) -> Step {
    loop {
        if !within_deadline() {
            return Step::Held(HoldReason::UnconfirmedAfterDeadline);
        }
        match timeout(STATUS_BUDGET, link.running_version()).await {
            Err(_) => return Step::Held(HoldReason::UnreadableRunningVersion),
            Ok(Err(LinkError::UnreadableVersion)) => {
                return Step::Held(HoldReason::UnreadableRunningVersion);
            }
            Ok(Ok(running)) => {
                let step = after_reconnect_read(&running, t, within_deadline());
                if step != Step::PollRunning(NextState::Verifying) {
                    return step;
                }
            }
            Ok(Err(LinkError::SessionExpired)) => return Step::RefreshAuthThenRead,
            Ok(Err(_)) => {}
        }
        if within_deadline() {
            sleep(POLL_INTERVAL).await;
        }
    }
}

/// Separate-intent write sequence for one activation (discard, upload,
/// reboot are distinct B5c intents owned by the caller/engine).
pub async fn activate<L: Link>(link: &mut L, image: &[u8], t: &Target<'_>) -> Step {
    if !image_matches_digest(image, t.sha256) {
        return Step::Held(HoldReason::ImageDigestMismatch);
    }
    if let Err(reason) = check_evidence(BENCH_EVIDENCE, t) {
        return Step::Held(reason);
    }
    match link.discard().await {
        Ok(()) => {}
        Err(e) => return on_write_error(&e),
    }
    let status = match bounded_upload(link, image, UPLOAD_BUDGET).await {
        None => return Step::Held(HoldReason::UnconfirmedAfterDeadline),
        Some(Ok(s)) => s,
        Some(Err(LinkError::LostReply)) => match bounded_status(link, STATUS_BUDGET).await {
            Some(Ok(s)) => return recover_after_lost_write(&s, "", t),
            None => return Step::Held(HoldReason::UnconfirmedAfterDeadline),
            Some(Err(e2)) => return on_write_error(&e2),
        },
        Some(Err(e)) => return on_write_error(&e),
    };
    match after_upload(&status, t) {
        Step::Reboot(_) => match link.reboot().await {
            Ok(()) => Step::PollRunning(NextState::Reconnecting),
            Err(e) => on_write_error(&e),
        },
        other => other,
    }
}

#[cfg(test)]
mod tests {
    #![expect(
        clippy::unused_async_trait_impl,
        reason = "Fake link calls return immediately unless a timeout test delays them."
    )]
    use super::*;

    const OLD: &[u8] = include_bytes!("fixtures/device-old.json");
    const NEW: &[u8] = include_bytes!("fixtures/device-target.json");
    const FIN: &[u8] = include_bytes!("fixtures/upgrade-finished.json");
    const BAD: &[u8] = include_bytes!("fixtures/upgrade-incompatible.json");
    fn target() -> Target<'static> {
        Target {
            model: "Wave-Nano",
            sha256: "aa",
            target_version: "2.4.0",
            starting_version: "2.3.4",
        }
    }
    struct Fake {
        versions: std::collections::VecDeque<Result<String, LinkError>>,
        writes: Vec<&'static str>,
    }
    impl Link for Fake {
        async fn discard(&mut self) -> Result<(), LinkError> {
            self.writes.push("discard");
            Ok(())
        }
        async fn upload(&mut self, _: &[u8]) -> Result<UpgradeStatus, LinkError> {
            self.writes.push("upload");
            UpgradeStatus::parse(FIN).map_err(|_| LinkError::Transport)
        }
        async fn status(&mut self) -> Result<UpgradeStatus, LinkError> {
            UpgradeStatus::parse(FIN).map_err(|_| LinkError::Transport)
        }
        async fn reboot(&mut self) -> Result<(), LinkError> {
            self.writes.push("reboot");
            Ok(())
        }
        async fn running_version(&mut self) -> Result<String, LinkError> {
            self.versions
                .pop_front()
                .unwrap_or_else(|| Ok("2.3.4".into()))
        }
    }

    #[tokio::test]
    async fn stale_then_exact_verifies_only_on_second_read() {
        assert_eq!(running_version_of(OLD).as_deref(), Ok("2.3.4"));
        assert_eq!(running_version_of(NEW).as_deref(), Ok("2.4.0"));
        assert_eq!(
            after_reconnect_read("2.3.4", &target(), true),
            Step::PollRunning(NextState::Verifying)
        );
        assert_eq!(
            after_reconnect_read("2.4.0", &target(), true),
            Step::Verified(NextState::Succeeded)
        );
        let mut fake = Fake {
            versions: ["2.3.4", "2.4.0"]
                .into_iter()
                .map(|v| Ok(v.into()))
                .collect(),
            writes: vec![],
        };
        let mut ticks = 0;
        let step = poll_until_verified(&mut fake, &target(), || {
            ticks += 1;
            ticks < 10
        })
        .await;
        assert_eq!(step, Step::Verified(NextState::Succeeded));
    }

    #[tokio::test]
    async fn malformed_or_missing_running_version_holds() {
        for error in [LinkError::UnreadableVersion] {
            let mut fake = Fake {
                versions: [Err(error)].into_iter().collect(),
                writes: vec![],
            };
            assert_eq!(
                poll_until_verified(&mut fake, &target(), || true).await,
                Step::Held(HoldReason::UnreadableRunningVersion)
            );
        }
        for body in [b"{}".as_slice(), b"{\"identification\":{}}"] {
            let mut fake = Fake {
                versions: [running_version_of(body)].into_iter().collect(),
                writes: vec![],
            };
            assert_eq!(
                poll_until_verified(&mut fake, &target(), || true).await,
                Step::Held(HoldReason::UnreadableRunningVersion)
            );
        }
    }

    #[tokio::test]
    async fn mismatched_image_holds_before_any_write() {
        let mut t = target();
        t.sha256 = "00";
        let mut fake = Fake {
            versions: std::collections::VecDeque::default(),
            writes: vec![],
        };
        assert_eq!(
            activate(&mut fake, b"wave-image", &t).await,
            Step::Held(HoldReason::ImageDigestMismatch)
        );
        assert_eq!(fake.writes, [] as [&str; 0]);
    }

    #[tokio::test]
    async fn upload_budget_holds_timed_out_attempt() {
        struct SlowUpload;
        impl Link for SlowUpload {
            async fn discard(&mut self) -> Result<(), LinkError> {
                Ok(())
            }
            async fn upload(&mut self, _: &[u8]) -> Result<UpgradeStatus, LinkError> {
                tokio::time::sleep(Duration::from_secs(10)).await;
                Ok(UpgradeStatus::Idle)
            }
            async fn status(&mut self) -> Result<UpgradeStatus, LinkError> {
                Ok(UpgradeStatus::Idle)
            }
            async fn reboot(&mut self) -> Result<(), LinkError> {
                Ok(())
            }
            async fn running_version(&mut self) -> Result<String, LinkError> {
                Ok(String::new())
            }
        }
        let image = b"wave-image";
        let mut fake = SlowUpload;
        assert!(
            bounded_upload(&mut fake, image, Duration::from_millis(10))
                .await
                .is_none()
        );
    }

    #[tokio::test]
    async fn status_budget_holds_timed_out_attempt() {
        struct SlowStatus;
        impl Link for SlowStatus {
            async fn discard(&mut self) -> Result<(), LinkError> {
                Ok(())
            }
            async fn upload(&mut self, _: &[u8]) -> Result<UpgradeStatus, LinkError> {
                Err(LinkError::LostReply)
            }
            async fn status(&mut self) -> Result<UpgradeStatus, LinkError> {
                tokio::time::sleep(Duration::from_secs(10)).await;
                Ok(UpgradeStatus::Idle)
            }
            async fn reboot(&mut self) -> Result<(), LinkError> {
                Ok(())
            }
            async fn running_version(&mut self) -> Result<String, LinkError> {
                Ok(String::new())
            }
        }
        let mut fake = SlowStatus;
        assert!(
            bounded_status(&mut fake, Duration::from_millis(10))
                .await
                .is_none()
        );
    }

    #[test]
    fn finished_and_stale_are_not_activation() {
        let fin = UpgradeStatus::parse(FIN).unwrap();
        assert_eq!(
            after_upload(&fin, &target()),
            Step::Reboot(NextState::Rebooting)
        );
        assert_eq!(
            after_reconnect_read("2.3.4", &target(), false),
            Step::Held(HoldReason::UnconfirmedAfterDeadline)
        );
        let wrong_target = Target {
            target_version: "2.5.0",
            ..target()
        };
        assert_eq!(
            after_upload(&fin, &wrong_target),
            Step::Held(HoldReason::TargetMismatch)
        );
    }

    #[test]
    fn incompatible_image_holds() {
        let bad = UpgradeStatus::parse(BAD).unwrap();
        assert_eq!(
            after_upload(&bad, &target()),
            Step::Held(HoldReason::IncompatibleImage)
        );
        assert_eq!(
            after_status(&bad, &target()),
            Step::Held(HoldReason::IncompatibleImage)
        );
    }

    #[test]
    fn no_bench_evidence_fails_closed() {
        assert_eq!(
            check_evidence(BENCH_EVIDENCE, &target()),
            Err(HoldReason::NoBenchEvidence)
        );
        let ev = [BenchEvidence {
            model: "Wave-Nano",
            starting_version: "2.3.4",
            sha256: "aa",
            target_version: "2.4.0",
        }];
        assert_eq!(check_evidence(&ev, &target()), Ok(()));
        let wrong_model = [BenchEvidence {
            model: "Wave-Pro",
            starting_version: "2.3.4",
            ..ev[0]
        }];
        assert_eq!(
            check_evidence(&wrong_model, &target()),
            Err(HoldReason::NoBenchEvidence)
        );
        let wrong_target = [BenchEvidence {
            target_version: "2.5.0",
            ..ev[0]
        }];
        assert_eq!(
            check_evidence(&wrong_target, &target()),
            Err(HoldReason::NoBenchEvidence)
        );
    }

    #[test]
    fn lost_reply_recovers_by_reading_status_first() {
        assert_eq!(
            on_write_error(&LinkError::LostReply),
            Step::PollStatus(NextState::Activating)
        );
        let fin = UpgradeStatus::parse(FIN).unwrap();
        assert_eq!(
            recover_after_lost_write(&fin, "2.3.4", &target()),
            Step::Reboot(NextState::Rebooting)
        );
        assert_eq!(
            on_write_error(&LinkError::SessionExpired),
            Step::RefreshAuthThenRead
        );
    }

    #[test]
    fn idle_upgrade_status_accepts_an_empty_status_field() {
        for body in [
            r#"{"status":"idle"}"#,
            r#"{"status":"none"}"#,
            "{}",
            r#"{"status":null}"#,
            r#"{"status":""}"#,
        ] {
            assert_eq!(
                UpgradeStatus::parse(body.as_bytes()),
                Ok(UpgradeStatus::Idle)
            );
        }
    }

    #[test]
    fn active_and_unexpected_upgrade_statuses_never_parse_as_idle() {
        for token in ["in_progress", "running", "uploading"] {
            let body = format!(r#"{{"status":"{token}","progressPercent":12}}"#);
            assert_eq!(
                UpgradeStatus::parse(body.as_bytes()),
                Ok(UpgradeStatus::InProgress { percent: Some(12) })
            );
        }
        for body in [
            "[]",
            "null",
            "",
            r#"{"status":false}"#,
            r#"{"status":"ready"}"#,
            r#"{"progressPercent":12}"#,
            r#"{"metadata":{"version":"4.1.2"}}"#,
        ] {
            assert!(UpgradeStatus::parse(body.as_bytes()).is_err(), "{body}");
        }
    }

    #[test]
    fn unknown_status_and_versions_hold() {
        assert!(UpgradeStatus::parse(b"{\"status\":\"mystery\"}").is_err());
        assert_eq!(
            after_reconnect_read("9.9.9", &target(), true),
            Step::Held(HoldReason::UnexpectedVersion("9.9.9".into()))
        );
        assert_eq!(INACTIVE_PARTITION, Unknown::Unknown);
        assert_eq!(ROLLBACK, Unknown::Unknown);
        assert_eq!(NextState::Succeeded.attempt_str(), "succeeded");
    }
}
