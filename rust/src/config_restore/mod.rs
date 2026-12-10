//! Pure restore patch builder (Manager 2.0.0 slice B8e, part 1).
//!
//! Given a live read and a scrubbed snapshot of the same device, plus an
//! approved field list, build the nonsecret field patch that would restore
//! the snapshot values, or a [`HoldReason`] explaining why no patch may be
//! built. This module performs no IO, applies nothing, and never copies a
//! credential out of a snapshot: current credentials always stay as they are.

use std::collections::BTreeMap;
use std::fmt;

use crate::snapshots::MARKER;
use serde_json::Value;

pub mod apply;

/// Field names (final path segment) that carry credentials and must never
/// enter a restore patch. Mirrors the fields scrubbed in `snapshots::scrub`:
/// user passwords and keys, and SNMP communities and passwords.
const SECRET_SEGMENTS: &[&str] = &[
    "password",
    "password_hash",
    "authorized_keys",
    "ssh_key",
    "community",
    "v2_ro_community",
    "v2_rw_community",
];

/// Vendor and model pairs with a proven write path, as
/// `(vendor, model)` in lowercase. Only Tachyon is allow-listed so far;
/// every other combination holds with "no write proof".
const WRITE_PROOF_ALLOW_LIST: &[(&str, &str)] = &[("tachyon", "tachyon")];

/// Device identity that must agree between the live read and the snapshot.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DeviceIdentity {
    pub vendor: String,
    pub model: String,
    pub firmware_major: u32,
    pub export_schema: String,
}

impl DeviceIdentity {
    pub fn new(
        vendor: impl Into<String>,
        model: impl Into<String>,
        firmware_major: u32,
        export_schema: impl Into<String>,
    ) -> Self {
        Self {
            vendor: vendor.into(),
            model: model.into(),
            firmware_major,
            export_schema: export_schema.into(),
        }
    }
}

/// One config read: the identity it was read under, and the config itself
/// as a JSON value. Field paths in the approved list are JSON Pointers
/// into `config`, for example `/system/name`.
#[derive(Clone, Debug, PartialEq)]
pub struct RestoreView {
    pub identity: DeviceIdentity,
    pub config: Value,
}

impl RestoreView {
    pub fn new(identity: DeviceIdentity, config: Value) -> Self {
        Self { identity, config }
    }
}

/// Why no patch may be built. The `Display` text is the operator-facing
/// reason string.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum HoldReason {
    WrongVendor,
    WrongModel,
    WrongMajor,
    WrongSchema,
    NoWriteProof,
    /// An approved field is a secret field; credentials are never copied
    /// from a snapshot into a patch.
    SecretField(String),
    /// An approved field's snapshot value is, or contains, the scrub
    /// marker. A placeholder is never restored as if it were a value.
    RedactedMarker(String),
    /// An approved field is not a well-formed JSON Pointer.
    InvalidApprovedField(String),
}

impl fmt::Display for HoldReason {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::WrongVendor => f.write_str("wrong vendor"),
            Self::WrongModel => f.write_str("wrong model"),
            Self::WrongMajor => f.write_str("wrong major"),
            Self::WrongSchema => f.write_str("wrong schema"),
            Self::NoWriteProof => f.write_str("no write proof"),
            Self::SecretField(path) => write!(f, "secret field: {path}"),
            Self::RedactedMarker(path) => write!(f, "redacted marker value: {path}"),
            Self::InvalidApprovedField(path) => write!(f, "invalid approved field: {path}"),
        }
    }
}

impl std::error::Error for HoldReason {}

/// Result of building a restore patch.
#[derive(Clone, Debug, PartialEq)]
pub enum RestoreOutcome {
    /// Nonsecret fields to write, keyed by JSON Pointer. Never empty;
    /// an empty result is [`RestoreOutcome::NoOp`].
    Patch(BTreeMap<String, Value>),
    /// Live already matches the snapshot on every approved field.
    NoOp,
    /// No patch may be built, for the given reason.
    Hold(HoldReason),
}

impl RestoreOutcome {
    pub fn hold_reason(&self) -> Option<&HoldReason> {
        match self {
            Self::Hold(reason) => Some(reason),
            Self::Patch(_) | Self::NoOp => None,
        }
    }

    pub fn patch(&self) -> Option<&BTreeMap<String, Value>> {
        match self {
            Self::Patch(patch) => Some(patch),
            Self::NoOp | Self::Hold(_) => None,
        }
    }
}

/// Build the nonsecret restore patch from `live` toward `snapshot`.
///
/// Checks, in order:
///
/// 1. Identity: vendor, model, firmware major, and export schema must
///    match between the two views, or the result is a hold naming the
///    mismatch.
/// 2. Write proof: the (vendor, model) pair must be allow-listed, or the
///    result holds with "no write proof".
/// 3. Per approved field, in list order: a secret field holds, a snapshot
///    value equal to or containing the scrub marker holds, a field the
///    live read already matches is left out, and fields outside the
///    approved list never enter the patch.
///
/// An empty patch is [`RestoreOutcome::NoOp`], not an error. This function
/// is pure: it applies nothing and calls no executor.
pub fn build_restore_patch(
    live: &RestoreView,
    snapshot: &RestoreView,
    approved_fields: &[&str],
) -> RestoreOutcome {
    if let Err(reason) = check_identity(&live.identity, &snapshot.identity) {
        return RestoreOutcome::Hold(reason);
    }
    if !has_write_proof(&snapshot.identity) {
        return RestoreOutcome::Hold(HoldReason::NoWriteProof);
    }

    let mut patch = BTreeMap::new();
    for &field in approved_fields {
        if !valid_pointer(field) {
            return RestoreOutcome::Hold(HoldReason::InvalidApprovedField(field.into()));
        }
        if is_secret_path(field) {
            return RestoreOutcome::Hold(HoldReason::SecretField(field.into()));
        }
        let Some(snapshot_value) = snapshot.config.pointer(field) else {
            continue;
        };
        if contains_marker(snapshot_value) {
            return RestoreOutcome::Hold(HoldReason::RedactedMarker(field.into()));
        }
        if live.config.pointer(field) == Some(snapshot_value) {
            continue;
        }
        patch.insert(field.to_string(), snapshot_value.clone());
    }

    if patch.is_empty() {
        RestoreOutcome::NoOp
    } else {
        RestoreOutcome::Patch(patch)
    }
}

fn check_identity(live: &DeviceIdentity, snapshot: &DeviceIdentity) -> Result<(), HoldReason> {
    if !live.vendor.eq_ignore_ascii_case(&snapshot.vendor) {
        return Err(HoldReason::WrongVendor);
    }
    if !live.model.eq_ignore_ascii_case(&snapshot.model) {
        return Err(HoldReason::WrongModel);
    }
    if live.firmware_major != snapshot.firmware_major {
        return Err(HoldReason::WrongMajor);
    }
    if !live
        .export_schema
        .eq_ignore_ascii_case(&snapshot.export_schema)
    {
        return Err(HoldReason::WrongSchema);
    }
    Ok(())
}

fn has_write_proof(identity: &DeviceIdentity) -> bool {
    let vendor = identity.vendor.trim().to_ascii_lowercase();
    let model = identity.model.trim().to_ascii_lowercase();
    WRITE_PROOF_ALLOW_LIST
        .iter()
        .any(|&(allowed_vendor, allowed_model)| vendor == allowed_vendor && model == allowed_model)
}

/// A path is secret when any segment names a credential field, so nested
/// paths such as `/system/users/0/password` are caught as well as a bare
/// secret field approved on its own.
fn is_secret_path(path: &str) -> bool {
    path.split('/')
        .any(|segment| SECRET_SEGMENTS.contains(&segment.to_ascii_lowercase().as_str()))
}

fn contains_marker(value: &Value) -> bool {
    match value {
        Value::String(text) => text == MARKER,
        Value::Array(items) => items.iter().any(contains_marker),
        Value::Object(fields) => fields.values().any(contains_marker),
        _ => false,
    }
}

fn valid_pointer(path: &str) -> bool {
    path.starts_with('/') && path.split('/').skip(1).all(|segment| !segment.is_empty())
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    fn tachyon() -> DeviceIdentity {
        DeviceIdentity::new("Tachyon", "Tachyon", 2, "export-v1")
    }

    fn view(identity: DeviceIdentity, config: Value) -> RestoreView {
        RestoreView::new(identity, config)
    }

    fn live_and_snapshot(live_config: Value, snapshot_config: Value) -> (RestoreView, RestoreView) {
        (
            view(tachyon(), live_config),
            view(tachyon(), snapshot_config),
        )
    }

    #[test]
    fn wrong_major_holds() {
        let (live, _) = live_and_snapshot(json!({"system": {"name": "a"}}), json!({}));
        let snapshot = view(
            DeviceIdentity::new("Tachyon", "Tachyon", 1, "export-v1"),
            json!({"system": {"name": "b"}}),
        );

        let outcome = build_restore_patch(&live, &snapshot, &["/system/name"]);

        assert_eq!(outcome.hold_reason(), Some(&HoldReason::WrongMajor));
        assert_eq!(outcome.hold_reason().unwrap().to_string(), "wrong major");
        assert!(outcome.patch().is_none());
    }

    #[test]
    fn wrong_schema_holds() {
        let (live, _) = live_and_snapshot(json!({"system": {"name": "a"}}), json!({}));
        let snapshot = view(
            DeviceIdentity::new("Tachyon", "Tachyon", 2, "export-v9"),
            json!({"system": {"name": "b"}}),
        );

        let outcome = build_restore_patch(&live, &snapshot, &["/system/name"]);

        assert_eq!(outcome.hold_reason(), Some(&HoldReason::WrongSchema));
        assert_eq!(outcome.hold_reason().unwrap().to_string(), "wrong schema");
        assert!(outcome.patch().is_none());
    }

    #[test]
    fn marker_value_refused() {
        let (live, snapshot) = live_and_snapshot(
            json!({"system": {"name": "live-name"}}),
            json!({"system": {"name": MARKER}}),
        );

        let outcome = build_restore_patch(&live, &snapshot, &["/system/name"]);

        assert_eq!(
            outcome.hold_reason(),
            Some(&HoldReason::RedactedMarker("/system/name".into()))
        );
        assert!(outcome.patch().is_none());
    }

    #[test]
    fn secret_field_never_in_patch() {
        let (live, snapshot) = live_and_snapshot(
            json!({"system": {"users": [{"username": "op", "password": "live-value"}]}}),
            json!({"system": {"users": [{"username": "op", "password": "snapshot-value"}]}}),
        );

        let outcome = build_restore_patch(&live, &snapshot, &["/system/users/0/password"]);

        assert_eq!(
            outcome.hold_reason(),
            Some(&HoldReason::SecretField("/system/users/0/password".into()))
        );
        assert!(outcome.patch().is_none());
    }

    #[test]
    fn unchanged_fields_left_out() {
        let (live, snapshot) = live_and_snapshot(
            json!({"system": {"name": "same"}, "network": {"mode": "dhcp"}}),
            json!({"system": {"name": "same"}, "network": {"mode": "static"}}),
        );

        let outcome = build_restore_patch(&live, &snapshot, &["/system/name", "/network/mode"]);

        let patch = outcome.patch().expect("changed field should be patched");
        assert!(!patch.contains_key("/system/name"));
        assert_eq!(patch.get("/network/mode"), Some(&json!("static")));

        let same = build_restore_patch(&live, &live, &["/system/name"]);
        assert_eq!(same, RestoreOutcome::NoOp);
    }

    #[test]
    fn unapproved_field_ignored() {
        let (live, snapshot) = live_and_snapshot(
            json!({"system": {"name": "live-name", "extra_note": "live"}}),
            json!({"system": {"name": "snap-name", "extra_note": "snap"}}),
        );

        let outcome = build_restore_patch(&live, &snapshot, &["/system/name"]);

        let patch = outcome.patch().expect("approved change should be patched");
        assert_eq!(patch.len(), 1);
        assert_eq!(patch.get("/system/name"), Some(&json!("snap-name")));
        assert!(!patch.contains_key("/system/extra_note"));
    }

    #[test]
    fn non_tachyon_holds() {
        let identity = DeviceIdentity::new("OtherVendor", "OtherModel", 2, "export-v1");
        let live = view(identity.clone(), json!({"system": {"name": "a"}}));
        let snapshot = view(identity, json!({"system": {"name": "b"}}));

        let outcome = build_restore_patch(&live, &snapshot, &["/system/name"]);

        assert_eq!(outcome.hold_reason(), Some(&HoldReason::NoWriteProof));
        assert_eq!(outcome.hold_reason().unwrap().to_string(), "no write proof");
        assert!(outcome.patch().is_none());
    }
}
