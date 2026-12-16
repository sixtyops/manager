//! ePMP firmware operations over a pinned, authenticated session.
//!
//! The dispatcher owns durable intents and authorizes each mutating request.
//! A fresh read must confirm the new active version and the old inactive bank.

use serde_json::Value;
#[cfg(test)]
use serde_json::json;

use super::{sku::version_core, string};

const RUNNING_KEY: &str = "cambiumCurrentuImageVersion";
const INACTIVE_KEY: &str = "cambiumCurrentuImageIVersion";
const READY_STATUS: i64 = 7;

/// ePMP versions are three numeric components, e.g. `5.11.1`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
struct Version(u32, u32, u32);

impl Version {
    fn parse(value: &str) -> Option<Self> {
        let mut parts = value.split('.');
        let mut nums = [0u32; 3];
        for slot in &mut nums {
            let part = parts.next()?;
            if part.is_empty() || !part.bytes().all(|b| b.is_ascii_digit()) {
                return None;
            }
            *slot = part.parse().ok()?;
            if slot.to_string() != part {
                return None;
            }
        }
        (parts.next().is_none()).then_some(Self(nums[0], nums[1], nums[2]))
    }
}

/// Verified device capability, established by bench evidence. Never guessed
/// from the running version alone.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Capability {
    ExplicitTriggerVerified,
    Unverified,
}

/// The two ePMP activation paths.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Path {
    /// Pre-5.11: one upload flashes and becomes ready on its own.
    LegacyUpload,
    /// 5.11+: upload, then an explicit trigger, then ready.
    UploadThenTrigger,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum HoldReason {
    /// No bench approval covers this exact model/running/target tuple.
    NoBenchEvidence,
    /// Running version is unparseable, so no path can be selected.
    UnknownRunningVersion,
    /// 5.11+ path needs a verified explicit-trigger capability.
    UnverifiedCapability,
    /// Approved path in the evidence does not match the running version.
    PathMismatch,
    /// Inactive bank version is absent or unparseable.
    UnknownInactiveBank,
    /// Running version is not the approved target (incl. ready-but-not-target).
    RunningNotTarget,
    /// Banks are known but do not prove the expected swap.
    BankMismatch,
    /// Proof is missing after an uncertain reply; hold for fresh reads.
    #[cfg(test)]
    UncertainOutcome,
    /// Bank reads require a new authenticated session after reboot.
    #[cfg(test)]
    StaleSession,
    /// The session predates the reboot being verified.
    #[cfg(test)]
    PreRebootSession,
    /// Authentication failed, so no bank read is valid.
    #[cfg(test)]
    AuthenticationFailed,
}

/// One bench-approved combination. Approval is exact: model, running version
/// and target version must all match. `second_pass` records whether approved
/// bank policy permits a second reboot pass when fresh state proves it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct BenchApproval {
    model: &'static str,
    running_version: &'static str,
    target_version: &'static str,
    path: Path,
    second_pass: bool,
}

/// Approved combinations. Empty on purpose: the cited evidence
/// (`bench-evidence/cambium/Force_300-25/5.11.1/upgrade-capture-summary.md`)
/// is not in this repository, so every combination fails closed until a
/// bench run adds an exact entry here.
const APPROVED: &[BenchApproval] = &[];

/// Select the path from the running version and verified capability.
fn select_path(running: &str, capability: Capability) -> Result<Path, HoldReason> {
    let version = version_core(running)
        .and_then(Version::parse)
        .ok_or(HoldReason::UnknownRunningVersion)?;
    if version >= Version(5, 11, 0) {
        match capability {
            Capability::ExplicitTriggerVerified => Ok(Path::UploadThenTrigger),
            Capability::Unverified => Err(HoldReason::UnverifiedCapability),
        }
    } else {
        Ok(Path::LegacyUpload)
    }
}

/// Resolve the activation path for one device, failing closed when no bench
/// approval covers the exact tuple or states a different path.
fn approved_path(
    approved: &[BenchApproval],
    model: &str,
    running: &str,
    target: &str,
    capability: Capability,
) -> Result<Path, HoldReason> {
    let approval = approved
        .iter()
        .find(|entry| {
            entry.model == model
                && entry.running_version == running
                && entry.target_version == target
        })
        .ok_or(HoldReason::NoBenchEvidence)?;
    let path = select_path(running, capability)?;
    if path != approval.path {
        return Err(HoldReason::PathMismatch);
    }
    Ok(path)
}

/// Both bank versions, read separately. `inactive` is `None` (unknown) when
/// the device reports nothing parseable for the inactive bank.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Banks {
    running_version: String,
    inactive_version: Option<String>,
}

fn parse_banks(props: &serde_json::Map<String, Value>) -> Option<Banks> {
    let running = string(props, RUNNING_KEY)?.to_owned();
    Version::parse(version_core(&running)?)?;
    let inactive = string(props, INACTIVE_KEY)
        .filter(|value| version_core(value).and_then(Version::parse).is_some())
        .map(str::to_owned);
    Some(Banks {
        running_version: running,
        inactive_version: inactive,
    })
}

/// Authentication state presented to the bank-read decision boundary.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum BankSession {
    FreshAuthenticatedAfterReboot,
    #[cfg(test)]
    Stale,
    #[cfg(test)]
    PreReboot,
    #[cfg(test)]
    AuthenticationFailed,
}

/// Bank state accepted only after authentication on the current boot.
#[derive(Debug, Clone, PartialEq, Eq)]
struct FreshBanks(Banks);

fn read_banks(
    props: &serde_json::Map<String, Value>,
    session: BankSession,
) -> Result<FreshBanks, HoldReason> {
    match session {
        BankSession::FreshAuthenticatedAfterReboot => parse_banks(props)
            .map(FreshBanks)
            .ok_or(HoldReason::UnknownRunningVersion),
        #[cfg(test)]
        BankSession::Stale => Err(HoldReason::StaleSession),
        #[cfg(test)]
        BankSession::PreReboot => Err(HoldReason::PreRebootSession),
        #[cfg(test)]
        BankSession::AuthenticationFailed => Err(HoldReason::AuthenticationFailed),
    }
}

/// Attempt-event shape: running version after verification, inactive version
/// or `null` when unknown.
#[cfg(test)]
fn bank_event(banks: &Banks) -> Value {
    json!({
        "running_version": banks.running_version,
        "inactive_version": banks.inactive_version,
    })
}

/// One device reply, classified by whether the device answered at all.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Reply {
    /// The device answered: HTTP status plus the application `success` flag
    /// and, for status polls, the numeric `status` value.
    Answered {
        http_ok: bool,
        app_success: bool,
        status: Option<i64>,
    },
    /// No usable reply. The write may or may not have landed.
    #[cfg(test)]
    Lost,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum StageVerdict {
    /// HTTP + application success and ready status: reboot may follow.
    Ready,
    InProgress,
    /// The device answered with failure; nothing was staged by this reply.
    Failed,
    /// Ambiguous: re-read before deciding. Never switch path here.
    Uncertain,
}

#[cfg(test)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum TriggerDecision {
    Dispatch,
    Hold,
    NotRequired,
}

#[cfg(test)]
fn trigger_decision(path: Path, reply: Reply) -> TriggerDecision {
    if path == Path::LegacyUpload {
        return TriggerDecision::NotRequired;
    }
    match classify_stage(reply) {
        StageVerdict::Ready => TriggerDecision::Dispatch,
        _ => TriggerDecision::Hold,
    }
}

fn may_reboot(reply: Reply) -> bool {
    classify_stage(reply) == StageVerdict::Ready
}

fn classify_stage(reply: Reply) -> StageVerdict {
    match reply {
        #[cfg(test)]
        Reply::Lost => StageVerdict::Uncertain,
        Reply::Answered { status: None, .. } => StageVerdict::Uncertain,
        Reply::Answered { http_ok: false, .. }
        | Reply::Answered {
            app_success: false, ..
        } => StageVerdict::Failed,
        Reply::Answered {
            status: Some(status),
            ..
        } if status == READY_STATUS => StageVerdict::Ready,
        Reply::Answered {
            status: Some(_), ..
        } => StageVerdict::InProgress,
    }
}

/// Decision after reconnect (fresh auth) and a fresh bank read.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum BankVerdict {
    /// Running is the target and inactive is the starting version: swap proven.
    Succeeded,
    /// Running is still the starting version and inactive is the target:
    /// activation did not take. A second pass (reboot only, never re-upload)
    /// is allowed only when the approved policy permits it.
    SecondPassApproved,
    SecondPassNotApproved,
    Held(HoldReason),
}

fn verify_banks(
    banks: &FreshBanks,
    approved: &[BenchApproval],
    model: &str,
    starting_version: &str,
    target_version: &str,
) -> BankVerdict {
    let banks = &banks.0;
    let Some(approval) = approved.iter().find(|entry| {
        entry.model == model
            && entry.running_version == starting_version
            && entry.target_version == target_version
    }) else {
        return BankVerdict::Held(HoldReason::NoBenchEvidence);
    };
    if banks.running_version == target_version {
        return match banks.inactive_version.as_deref() {
            Some(inactive) if inactive == starting_version => BankVerdict::Succeeded,
            Some(_) => BankVerdict::Held(HoldReason::BankMismatch),
            None => BankVerdict::Held(HoldReason::UnknownInactiveBank),
        };
    }
    if banks.running_version == starting_version
        && banks.inactive_version.as_deref() == Some(target_version)
    {
        return if approval.second_pass {
            BankVerdict::SecondPassApproved
        } else {
            BankVerdict::SecondPassNotApproved
        };
    }
    // Covers a ready reply whose approved version never became running, an
    // unknown inactive bank, and any bank pair that proves nothing.
    if banks.inactive_version.is_none() {
        BankVerdict::Held(HoldReason::UnknownInactiveBank)
    } else {
        BankVerdict::Held(HoldReason::RunningNotTarget)
    }
}

/// What to do after an uncertain activation reply. The caller re-reads the
/// session, the stage and both banks first; this keeps the selected path and
/// only ever holds or proceeds on proven fresh state.
#[cfg(test)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum UncertainAction {
    /// Fresh banks prove the target is staged in the inactive bank.
    ProceedFromFreshState,
    Hold(HoldReason),
}

#[cfg(test)]
fn on_uncertain_activation(
    _selected: Path,
    fresh_session: bool,
    fresh_stage_ready: bool,
    banks: Option<&Banks>,
    starting_version: &str,
    target_version: &str,
) -> UncertainAction {
    match banks {
        Some(banks)
            if fresh_session
                && fresh_stage_ready
                && banks.running_version == starting_version
                && banks.inactive_version.as_deref() == Some(target_version) =>
        {
            UncertainAction::ProceedFromFreshState
        }
        _ => UncertainAction::Hold(HoldReason::UncertainOutcome),
    }
}

#[cfg(test)]
#[path = "firmware_tests.rs"]
mod tests;

pub(crate) fn proof(versions: Versions<'_>) -> Option<&'static BenchApproval> {
    APPROVED.iter().find(|row| {
        row.model == versions.model
            && row.running_version == versions.starting
            && row.target_version == versions.target
            && approved_path(
                APPROVED,
                versions.model,
                versions.starting,
                versions.target,
                match row.path {
                    Path::LegacyUpload => Capability::Unverified,
                    Path::UploadThenTrigger => Capability::ExplicitTriggerVerified,
                },
            )
            .is_ok()
    })
}

use std::time::Duration;
use tokio::time::{Instant, sleep, timeout_at};

use crate::{
    firmware::protocol::{Step, Versions, upload_form},
    read_contract::{Credential, Identity, ReadError, ReadOutcome, Target, tls},
};

use super::{MAX_STATUS, PollError, Radio, Session, flag, json_reply, property_map};

pub(crate) async fn run(
    target: Target<'_>,
    credential: &Credential<'_>,
    approval: &BenchApproval,
    step: Step<'_>,
    gate: impl Future<Output = bool> + Send,
) -> Result<Identity, ReadError> {
    let (client, verifier) = tls::client(target.approved_pin)?;
    let radio = Radio {
        client,
        base: format!("https://{}", target.address),
        port: target.address.port(),
        verifier: &verifier,
    };
    let reserve =
        (target.deadline.saturating_duration_since(Instant::now()) / 4).min(Duration::from_secs(1));
    let work_deadline = target.deadline - reserve;
    let mut session = None;
    let result = timeout_at(work_deadline, async {
        let sku = radio.sku().await?;
        let (id, generation, firmware) = sku.as_tuple();
        if target.expected.model != generation.model() {
            return Err(ReadError::IdentityMismatch);
        }
        radio
            .login(credential, &mut session)
            .await
            .map_err(read_error)?;
        let session = session.as_ref().ok_or(ReadError::Authentication)?;
        let poll = radio
            .read(session, &target, (id, generation), firmware)
            .await
            .map_err(read_error)?;
        let ReadOutcome::Verified { identity, .. } = poll.outcome else {
            return Err(ReadError::IdentityMismatch);
        };
        if matches!(step, Step::Verify) {
            let banks = bank_versions(&radio, session).await?;
            if verify_banks(
                &banks,
                std::slice::from_ref(approval),
                &identity.model,
                approval.running_version,
                approval.target_version,
            ) != BankVerdict::Succeeded
                || identity.firmware != approval.target_version
            {
                return Err(ReadError::InvalidResponse);
            }
        } else {
            if identity.firmware != approval.running_version {
                return Err(ReadError::IdentityMismatch);
            }
            execute(&radio, session, approval.path, step, gate).await?;
        }
        Ok(identity)
    })
    .await
    .unwrap_or(Err(ReadError::Deadline));
    if let Some(session) = session {
        let logout = timeout_at(target.deadline, radio.logout(&session)).await;
        if result.is_ok() && !matches!(logout, Ok(Ok(()))) {
            return Err(ReadError::SessionExpired);
        }
    }
    result
}

fn read_error(error: PollError) -> ReadError {
    match error {
        PollError::Read(error) => error,
        PollError::IncompleteExport => ReadError::InvalidResponse,
        _ => ReadError::Authentication,
    }
}

async fn bank_versions(radio: &Radio<'_>, session: &Session) -> Result<FreshBanks, ReadError> {
    let request = radio
        .post(session, "get_param")
        .form(&[("act", "config_regular"), ("debug", "true")]);
    let bytes = radio.reply("firmware_banks", request, MAX_STATUS).await?;
    let json = json_reply("firmware_banks", &bytes)?;
    let props = property_map(&json, "device_props")
        .filter(|_| flag(json.get("success"), 1))
        .ok_or(ReadError::InvalidResponse)?;
    read_banks(props, BankSession::FreshAuthenticatedAfterReboot)
        .map_err(|_| ReadError::InvalidResponse)
}

async fn status(radio: &Radio<'_>, session: &Session, path: Path) -> Result<Reply, ReadError> {
    let request = match path {
        Path::LegacyUpload => radio
            .post(session, "get_upload_status")
            .form(&[("debug", "true")]),
        Path::UploadThenTrigger => radio
            .post(session, "get_upgrade_status")
            .form(&[("type", "device"), ("debug", "true")]),
    };
    let bytes = radio.reply("firmware_status", request, MAX_STATUS).await?;
    let json = json_reply("firmware_status", &bytes)?;
    Ok(Reply::Answered {
        http_ok: true,
        app_success: success(&json),
        status: json.get("status").and_then(Value::as_i64),
    })
}

fn success(json: &super::Json) -> bool {
    flag(json.get("success"), 1) && json.get("error").is_none_or(|error| flag(Some(error), 0))
}

async fn wait_ready(radio: &Radio<'_>, session: &Session, path: Path) -> Result<(), ReadError> {
    loop {
        let reply = status(radio, session, path).await?;
        if may_reboot(reply) {
            return Ok(());
        }
        if classify_stage(reply) != StageVerdict::InProgress {
            return Err(ReadError::InvalidResponse);
        }
        sleep(Duration::from_secs(2)).await;
    }
}

async fn execute(
    radio: &Radio<'_>,
    session: &Session,
    path: Path,
    step: Step<'_>,
    gate: impl Future<Output = bool> + Send,
) -> Result<(), ReadError> {
    let request = match step {
        Step::Upload { artifact, filename } => {
            let endpoint = match path {
                Path::LegacyUpload => "local_upload_image",
                Path::UploadThenTrigger => "upload_sw_image_local",
            };
            radio
                .post(session, endpoint)
                .multipart(upload_form(artifact, filename, "image").await?)
        }
        Step::Activate if path == Path::LegacyUpload => {
            return wait_ready(radio, session, path).await;
        }
        Step::Activate => radio
            .post(session, "upgrade_sw_image_local")
            .form(&[("type", "device"), ("debug", "true")]),
        Step::Reboot => {
            wait_ready(radio, session, path).await?;
            radio.post(session, "reboot").form(&[("debug", "true")])
        }
        Step::Verify => return Ok(()),
    };
    if !gate.await {
        return Err(ReadError::InvalidResponse);
    }
    let bytes = radio.reply("firmware_write", request, MAX_STATUS).await?;
    let json = json_reply("firmware_write", &bytes)?;
    if !success(&json) {
        return Err(ReadError::InvalidResponse);
    }
    if (matches!(step, Step::Upload { .. }) && path == Path::LegacyUpload)
        || matches!(step, Step::Activate)
    {
        wait_ready(radio, session, path).await?;
    }
    Ok(())
}

#[cfg(test)]
pub(crate) fn fixture_proof(legacy: bool) -> &'static BenchApproval {
    const LEGACY: BenchApproval = BenchApproval {
        model: "ePMP AC",
        running_version: "4.6.2STA",
        target_version: "5.11.1",
        path: Path::LegacyUpload,
        second_pass: false,
    };
    const MODERN: BenchApproval = BenchApproval {
        model: "ePMP AC",
        running_version: "5.11.1",
        target_version: "5.11.2",
        path: Path::UploadThenTrigger,
        second_pass: false,
    };
    if legacy { &LEGACY } else { &MODERN }
}
