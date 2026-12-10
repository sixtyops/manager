//! ePMP firmware activation decisions (B7b, Manager 2.0.0 slice).
//!
//! States (mirrors the B7a attempt record): eligible -> staging -> staged ->
//! activating -> rebooting -> reconnecting -> verifying -> succeeded, with
//! held whenever proof is missing. This module owns only vendor decisions:
//! upload-path selection, stage-readiness classification, and bank readback.
//! Stage upload (B7a 2b) and the durable engine (B7a part 3) drive the I/O.
//!
//! Write boundaries: the caller must persist intent before the upload, before
//! the explicit trigger, and before reboot (via the attempt record). This
//! module performs no writes and no network I/O.
//!
//! Failure rules: fail closed without an exact bench approval for the
//! model/running/target tuple. Require HTTP success, application success and
//! ready status (7) before reboot. A lost reply is uncertain: re-read session,
//! stage and both banks, and never switch upload path on ambiguity. Unknown
//! inactive bank holds the attempt; it never succeeds on running version alone.

use serde_json::{Value, json};

use super::string;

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
    UncertainOutcome,
    /// Bank reads require a new authenticated session after reboot.
    StaleSession,
    /// The session predates the reboot being verified.
    PreRebootSession,
    /// Authentication failed, so no bank read is valid.
    AuthenticationFailed,
}

/// One bench-approved combination. Approval is exact: model, running version
/// and target version must all match. `second_pass` records whether approved
/// bank policy permits a second reboot pass when fresh state proves it.
#[derive(Debug, Clone, PartialEq, Eq)]
struct BenchApproval {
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
    let version = Version::parse(running).ok_or(HoldReason::UnknownRunningVersion)?;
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
    Version::parse(&running)?;
    let inactive = string(props, INACTIVE_KEY)
        .filter(|value| Version::parse(value).is_some())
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
    Stale,
    PreReboot,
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
        BankSession::Stale => Err(HoldReason::StaleSession),
        BankSession::PreReboot => Err(HoldReason::PreRebootSession),
        BankSession::AuthenticationFailed => Err(HoldReason::AuthenticationFailed),
    }
}

/// Attempt-event shape: running version after verification, inactive version
/// or `null` when unknown.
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

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum TriggerDecision {
    Dispatch,
    Hold,
    NotRequired,
}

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
        Reply::Lost | Reply::Answered { status: None, .. } => StageVerdict::Uncertain,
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
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum UncertainAction {
    /// Fresh banks prove the target is staged in the inactive bank.
    ProceedFromFreshState,
    Hold(HoldReason),
}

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
