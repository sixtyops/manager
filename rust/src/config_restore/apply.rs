//! Apply an approved restore patch to a device (B8e part 2).
//!
//! The patch comes from part 1 ([`super::build_restore_patch`]). Before any
//! write, a fresh live read rebuilds the patch; if the rebuilt patch differs
//! from the approved one, or building it holds, nothing is sent. The write
//! itself goes only through a [`RestoreDevice`], whose permit must come
//! from the B5c executor (`Queue::grant_permit` under a `DispatchFence`):
//! if granting fails, nothing is sent. Only Safe-class fields may be
//! written, the send carries exactly the patch fields (never a full
//! config), and a read-back must confirm every patch field. A mismatch, a
//! read-back error, or a lost reply is Unknown and is never resent.

use std::collections::BTreeMap;

use serde_json::Value;

use super::{HoldReason, RestoreOutcome, RestoreView, build_restore_patch};

/// Fields that are safe to restore automatically: they cannot drop a link,
/// change addressing, or alter radio behaviour. Everything else (network
/// mode, wireless, VLANs, routes, credentials) holds for a later slice.
pub const SAFE_FIELDS: &[&str] = &[
    "/system/name",
    "/system/hostname",
    "/system/description",
    "/system/location",
    "/system/contact",
    "/system/timezone",
    "/system/ntp/server",
    "/system/ntp/servers",
];

/// True when `path` is in the Safe class.
pub fn is_safe_field(path: &str) -> bool {
    SAFE_FIELDS.contains(&path)
}

/// Why a restore was held before anything was sent.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ApplyHold {
    /// The fresh live read failed, so the patch could not be rebuilt.
    LiveReadFailed(String),
    /// Rebuilding the patch from the fresh read held (part 1 reason).
    RebuildHeld(HoldReason),
    /// The rebuilt patch differs from the approved patch: live state
    /// changed since approval.
    PatchChanged,
    /// A patch field is outside the Safe class.
    NonSafeField(String),
    /// The B5c permit (or its fence) was refused.
    PermitDenied(String),
    /// Real restore dispatch is closed until bench evidence proves the
    /// partial-apply write path. Nothing was sent.
    PartialApplyUnproven,
}

impl std::fmt::Display for ApplyHold {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::LiveReadFailed(why) => write!(f, "live read failed: {why}"),
            Self::RebuildHeld(reason) => write!(f, "rebuild held: {reason}"),
            Self::PatchChanged => f.write_str("patch changed since approval"),
            Self::NonSafeField(path) => write!(f, "field outside Safe class: {path}"),
            Self::PermitDenied(why) => write!(f, "permit denied: {why}"),
            Self::PartialApplyUnproven => f.write_str("partial apply unproven"),
        }
    }
}

impl std::error::Error for ApplyHold {}

/// Why the outcome of a sent patch is unknown.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ApplyUnknown {
    /// The reply to the write was lost; the patch may have applied.
    LostReply,
    /// The send failed; it may have applied partially.
    SendFailed(String),
    /// Read-back could not be performed.
    ReadBackFailed(String),
    /// Read-back disagrees with the patch on this field.
    ReadBackMismatch(String),
}

impl std::fmt::Display for ApplyUnknown {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::LostReply => f.write_str("lost reply to restore write"),
            Self::SendFailed(why) => write!(f, "restore send failed: {why}"),
            Self::ReadBackFailed(why) => write!(f, "read-back failed: {why}"),
            Self::ReadBackMismatch(path) => write!(f, "read-back mismatch: {path}"),
        }
    }
}

impl std::error::Error for ApplyUnknown {}

/// Result of applying a restore patch.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ApplyOutcome {
    /// Every patch field was written once and confirmed by read-back.
    Applied { fields: usize },
    /// Live already matches the snapshot; nothing was sent.
    NoOp,
    /// Nothing was sent, for the given reason.
    Held(ApplyHold),
    /// The patch was sent (or may have been); the result is unknown.
    Unknown(ApplyUnknown),
}

/// How sending a patch can fail on the device side.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SendError {
    /// No reply arrived; the device may have applied the patch.
    LostReply,
    /// The send failed outright; it may still have applied partially.
    Failed(String),
}

/// A device that can apply a restore patch through the B5c executor.
///
/// Implementations must obtain `Permit` from the B5c executor under a
/// live `DispatchFence` (see `executor::permit`) and must send only the
/// patch fields they are given, never a full config.
pub trait RestoreDevice {
    type Permit;

    /// Fresh read of the live config, before any write.
    fn live_read(&mut self) -> Result<RestoreView, String>;
    /// Grant the B5c dispatch permit for this restore.
    fn grant_permit(&mut self) -> Result<Self::Permit, String>;
    /// Send exactly the patch fields, once, under the permit.
    fn send_patch(
        &mut self,
        permit: &Self::Permit,
        patch: &BTreeMap<String, Value>,
    ) -> Result<(), SendError>;
    /// Read the config back after a successful send.
    fn read_back(&mut self) -> Result<RestoreView, String>;
}

/// Apply `approved_patch` to `device`, restoring `snapshot` values.
///
/// Steps, in order: fresh live read and rebuild with part 1; the rebuilt
/// patch must equal `approved_patch` exactly or the result is Held with
/// zero sends. Every patch field must be Safe, or Held with zero sends.
/// Then exactly one permit is granted (failure: Held, zero sends) and the
/// patch fields are sent once. A send error is Unknown and is never
/// resent. After a successful send the device is read back; every patch
/// field must match, or the result is Unknown.
pub fn apply_restore_patch<D: RestoreDevice>(
    device: &mut D,
    snapshot: &RestoreView,
    approved_fields: &[&str],
    approved_patch: &BTreeMap<String, Value>,
) -> ApplyOutcome {
    let live = match device.live_read() {
        Ok(live) => live,
        Err(why) => return ApplyOutcome::Held(ApplyHold::LiveReadFailed(why)),
    };
    let patch = match build_restore_patch(&live, snapshot, approved_fields) {
        RestoreOutcome::Patch(rebuilt) => {
            if &rebuilt != approved_patch {
                return ApplyOutcome::Held(ApplyHold::PatchChanged);
            }
            rebuilt
        }
        RestoreOutcome::NoOp => {
            return if approved_patch.is_empty() {
                ApplyOutcome::NoOp
            } else {
                ApplyOutcome::Held(ApplyHold::PatchChanged)
            };
        }
        RestoreOutcome::Hold(reason) => {
            return ApplyOutcome::Held(ApplyHold::RebuildHeld(reason));
        }
    };

    for field in patch.keys() {
        if !is_safe_field(field) {
            return ApplyOutcome::Held(ApplyHold::NonSafeField(field.clone()));
        }
    }

    let permit = match device.grant_permit() {
        Ok(permit) => permit,
        Err(why) => return ApplyOutcome::Held(ApplyHold::PermitDenied(why)),
    };

    if let Err(error) = device.send_patch(&permit, &patch) {
        return ApplyOutcome::Unknown(match error {
            SendError::LostReply => ApplyUnknown::LostReply,
            SendError::Failed(why) => ApplyUnknown::SendFailed(why),
        });
    }

    let read_back = match device.read_back() {
        Ok(view) => view,
        Err(why) => return ApplyOutcome::Unknown(ApplyUnknown::ReadBackFailed(why)),
    };
    for (field, want) in &patch {
        if read_back.config.pointer(field) != Some(want) {
            return ApplyOutcome::Unknown(ApplyUnknown::ReadBackMismatch(field.clone()));
        }
    }

    ApplyOutcome::Applied {
        fields: patch.len(),
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;
    use crate::config_restore::{DeviceIdentity, RestoreView};

    fn tachyon() -> DeviceIdentity {
        DeviceIdentity::new("Tachyon", "Tachyon", 2, "export-v1")
    }

    fn view(config: Value) -> RestoreView {
        RestoreView::new(tachyon(), config)
    }

    /// Fake device: records every send. On a successful send it applies
    /// the patch to its config, unless `readback_config` is set.
    struct FakeDevice {
        live: RestoreView,
        config: Value,
        readback_config: Option<Value>,
        readback_error: bool,
        permit_ok: bool,
        send_error: Option<SendError>,
        grants: usize,
        sends: Vec<BTreeMap<String, Value>>,
        readbacks: usize,
    }

    impl FakeDevice {
        fn new(live_config: Value) -> Self {
            Self {
                live: view(live_config.clone()),
                config: live_config,
                readback_config: None,
                readback_error: false,
                permit_ok: true,
                send_error: None,
                grants: 0,
                sends: Vec::new(),
                readbacks: 0,
            }
        }
    }

    fn set_pointer(config: &mut Value, pointer: &str, value: Value) {
        let mut node = config;
        for segment in pointer.split('/').skip(1) {
            let segment = segment.replace("~1", "/").replace("~0", "~");
            node = &mut node[segment.as_str()];
        }
        *node = value;
    }

    impl RestoreDevice for FakeDevice {
        type Permit = ();

        fn live_read(&mut self) -> Result<RestoreView, String> {
            Ok(self.live.clone())
        }

        fn grant_permit(&mut self) -> Result<(), String> {
            self.grants += 1;
            if self.permit_ok {
                Ok(())
            } else {
                Err("fence stale".into())
            }
        }

        fn send_patch(
            &mut self,
            _permit: &(),
            patch: &BTreeMap<String, Value>,
        ) -> Result<(), SendError> {
            self.sends.push(patch.clone());
            if let Some(error) = &self.send_error {
                return Err(error.clone());
            }
            for (field, value) in patch {
                set_pointer(&mut self.config, field, value.clone());
            }
            Ok(())
        }

        fn read_back(&mut self) -> Result<RestoreView, String> {
            self.readbacks += 1;
            if self.readback_error {
                return Err("read timeout".into());
            }
            let config = self
                .readback_config
                .clone()
                .unwrap_or_else(|| self.config.clone());
            Ok(view(config))
        }
    }

    fn patch(entries: &[(&str, Value)]) -> BTreeMap<String, Value> {
        entries
            .iter()
            .map(|(k, v)| (k.to_string(), v.clone()))
            .collect()
    }

    #[test]
    fn ok_path_writes_once_and_reads_back() {
        let snapshot = view(json!({"system": {"name": "snap-name", "hostname": "snap-host"}}));
        let approved = patch(&[
            ("/system/name", json!("snap-name")),
            ("/system/hostname", json!("snap-host")),
        ]);
        let mut device = FakeDevice::new(
            json!({"system": {"name": "live-name", "hostname": "live-host", "extra": 1}}),
        );

        let outcome = apply_restore_patch(
            &mut device,
            &snapshot,
            &["/system/name", "/system/hostname"],
            &approved,
        );

        assert_eq!(outcome, ApplyOutcome::Applied { fields: 2 });
        assert_eq!(device.grants, 1);
        assert_eq!(device.sends.len(), 1);
        assert_eq!(device.sends[0], approved);
        assert!(!device.sends[0].contains_key("/system/extra"));
        assert_eq!(device.readbacks, 1);
    }

    #[test]
    fn live_changed_since_approval_holds_with_zero_writes() {
        let snapshot = view(json!({"system": {"name": "snap-name"}}));
        let approved = patch(&[("/system/name", json!("snap-name"))]);
        // Live already moved to the snapshot value since approval, so the
        // rebuilt patch is empty and no longer equals the approved patch.
        let mut device = FakeDevice::new(json!({"system": {"name": "snap-name"}}));

        let outcome = apply_restore_patch(&mut device, &snapshot, &["/system/name"], &approved);

        assert_eq!(outcome, ApplyOutcome::Held(ApplyHold::PatchChanged));
        assert_eq!(device.sends.len(), 0);
        assert_eq!(device.grants, 0);
    }

    #[test]
    fn fence_failure_sends_nothing() {
        let snapshot = view(json!({"system": {"name": "snap-name"}}));
        let approved = patch(&[("/system/name", json!("snap-name"))]);
        let mut device = FakeDevice::new(json!({"system": {"name": "live-name"}}));
        device.permit_ok = false;

        let outcome = apply_restore_patch(&mut device, &snapshot, &["/system/name"], &approved);

        assert_eq!(
            outcome,
            ApplyOutcome::Held(ApplyHold::PermitDenied("fence stale".into()))
        );
        assert_eq!(device.sends.len(), 0);
        assert_eq!(device.readbacks, 0);
    }

    #[test]
    fn read_back_mismatch_is_unknown() {
        let snapshot = view(json!({"system": {"name": "snap-name"}}));
        let approved = patch(&[("/system/name", json!("snap-name"))]);
        let mut device = FakeDevice::new(json!({"system": {"name": "live-name"}}));
        device.readback_config = Some(json!({"system": {"name": "other-name"}}));

        let outcome = apply_restore_patch(&mut device, &snapshot, &["/system/name"], &approved);

        assert_eq!(
            outcome,
            ApplyOutcome::Unknown(ApplyUnknown::ReadBackMismatch("/system/name".into()))
        );
        assert_eq!(device.sends.len(), 1);
    }

    #[test]
    fn read_back_error_is_unknown() {
        let snapshot = view(json!({"system": {"name": "snap-name"}}));
        let approved = patch(&[("/system/name", json!("snap-name"))]);
        let mut device = FakeDevice::new(json!({"system": {"name": "live-name"}}));
        device.readback_error = true;

        let outcome = apply_restore_patch(&mut device, &snapshot, &["/system/name"], &approved);

        assert_eq!(
            outcome,
            ApplyOutcome::Unknown(ApplyUnknown::ReadBackFailed("read timeout".into()))
        );
        assert_eq!(device.sends.len(), 1);
    }

    #[test]
    fn lost_reply_is_unknown_and_never_resent() {
        let snapshot = view(json!({"system": {"name": "snap-name"}}));
        let approved = patch(&[("/system/name", json!("snap-name"))]);
        let mut device = FakeDevice::new(json!({"system": {"name": "live-name"}}));
        device.send_error = Some(SendError::LostReply);

        let outcome = apply_restore_patch(&mut device, &snapshot, &["/system/name"], &approved);

        assert_eq!(outcome, ApplyOutcome::Unknown(ApplyUnknown::LostReply));
        assert_eq!(device.sends.len(), 1);
        assert_eq!(device.readbacks, 0);
    }

    #[test]
    fn failed_send_is_unknown_and_never_resent() {
        let snapshot = view(json!({"system": {"name": "snap-name"}}));
        let approved = patch(&[("/system/name", json!("snap-name"))]);
        let mut device = FakeDevice::new(json!({"system": {"name": "live-name"}}));
        device.send_error = Some(SendError::Failed("connection closed".into()));

        let outcome = apply_restore_patch(&mut device, &snapshot, &["/system/name"], &approved);

        assert_eq!(
            outcome,
            ApplyOutcome::Unknown(ApplyUnknown::SendFailed("connection closed".into()))
        );
        assert_eq!(device.sends.len(), 1);
        assert_eq!(device.readbacks, 0);
    }

    #[test]
    fn identity_drift_holds_with_zero_writes() {
        let snapshot = view(json!({"system": {"name": "snap-name"}}));
        let approved = patch(&[("/system/name", json!("snap-name"))]);
        let mut device = FakeDevice::new(json!({"system": {"name": "live-name"}}));
        device.live = RestoreView::new(
            DeviceIdentity::new("Tachyon", "Tachyon", 9, "export-v1"),
            json!({"system": {"name": "live-name"}}),
        );

        let outcome = apply_restore_patch(&mut device, &snapshot, &["/system/name"], &approved);

        assert_eq!(
            outcome,
            ApplyOutcome::Held(ApplyHold::RebuildHeld(
                crate::config_restore::HoldReason::WrongMajor
            ))
        );
        assert_eq!(device.sends.len(), 0);
        assert_eq!(device.grants, 0);
    }

    #[test]
    fn non_safe_field_holds_with_zero_writes() {
        let snapshot = view(json!({"network": {"mode": "static"}}));
        let approved = patch(&[("/network/mode", json!("static"))]);
        let mut device = FakeDevice::new(json!({"network": {"mode": "dhcp"}}));

        let outcome = apply_restore_patch(&mut device, &snapshot, &["/network/mode"], &approved);

        assert_eq!(
            outcome,
            ApplyOutcome::Held(ApplyHold::NonSafeField("/network/mode".into()))
        );
        assert_eq!(device.sends.len(), 0);
        assert_eq!(device.grants, 0);
    }
}
