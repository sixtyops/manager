// used by B8i client isolation slice
#![cfg_attr(not(test), allow(dead_code))]

//! Client isolation, applied only where capability is proven.
//!
//! This module assesses capability and builds the smallest vendor patch.
//! The caller must persist intent and dispatch through the staged runner
//! and common executor. There is no vendor adapter or bench-proven
//! combination yet, so production assessment always holds.

/// Wire field name reported by preview and trace events.
pub(crate) const FIELD: &str = "client_isolation";
/// Firmware observations older than this are stale and hold the target.
pub(crate) const MAX_FIRMWARE_AGE_MS: i64 = 180_000;

/// One proven vendor, model, firmware and apply-method combination.
/// An entry may be added only with bench evidence for that exact
/// combination; the adapter id names the vendor-local patch builder.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) struct Proven {
    pub(crate) vendor: &'static str,
    pub(crate) model: &'static str,
    pub(crate) firmware: &'static str,
    pub(crate) apply_method: &'static str,
    pub(crate) adapter_id: &'static str,
    /// Vendor-local field the adapter patches to the desired value.
    pub(crate) vendor_field: &'static str,
}

/// Proven combinations. Empty until bench evidence proves one, so every
/// production target currently holds with zero writes (fail closed).
pub(crate) const PROVEN: &[Proven] = &[];

/// The exact observed target presented for assessment.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) struct TargetKey<'a> {
    pub(crate) target_id: i64,
    pub(crate) vendor: &'a str,
    pub(crate) model: &'a str,
    pub(crate) apply_method: &'a str,
    pub(crate) firmware: Option<&'a str>,
    pub(crate) firmware_observed_at_ms: Option<i64>,
}

/// Why a target cannot be assessed as eligible.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum Gap {
    MissingFirmware,
    MissingObservationTime,
    StaleFirmware,
    UnprovenCombination,
}

/// Assess one target against the proven table. Exact vendor, model,
/// firmware and apply-method match on fresh firmware is required.
pub(crate) fn assess<'a>(
    key: &TargetKey<'a>,
    table: &'a [Proven],
    now_ms: i64,
) -> Result<&'a Proven, Gap> {
    let firmware = key
        .firmware
        .filter(|value| !value.is_empty())
        .ok_or(Gap::MissingFirmware)?;
    let observed = key
        .firmware_observed_at_ms
        .ok_or(Gap::MissingObservationTime)?;
    if observed > now_ms || now_ms - observed > MAX_FIRMWARE_AGE_MS {
        return Err(Gap::StaleFirmware);
    }
    table
        .iter()
        .find(|entry| {
            entry.vendor == key.vendor
                && entry.model == key.model
                && entry.firmware == firmware
                && entry.apply_method == key.apply_method
        })
        .ok_or(Gap::UnprovenCombination)
}

/// Preview view: always lists `client_isolation`; a gap is reported
/// instead of eligibility for an unproven combination.
pub(crate) fn preview(key: &TargetKey<'_>, table: &[Proven], now_ms: i64) -> Preview {
    Preview {
        field: FIELD,
        gap: assess(key, table, now_ms).err(),
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) struct Preview {
    pub(crate) field: &'static str,
    pub(crate) gap: Option<Gap>,
}

impl Preview {
    pub(crate) const fn eligible(self) -> bool {
        self.gap.is_none()
    }
}

/// Smallest vendor-local patch: set one proven vendor field.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) struct WritePlan {
    pub(crate) adapter_id: &'static str,
    pub(crate) vendor_field: &'static str,
    pub(crate) desired: bool,
}

impl Proven {
    pub(crate) const fn plan(self, desired: bool) -> WritePlan {
        WritePlan {
            adapter_id: self.adapter_id,
            vendor_field: self.vendor_field,
            desired,
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum IsolationState {
    Eligible,
    Approved,
    Applied,
    Verified,
    Held,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum IsolationEvent {
    Approve,
    WriteAccepted,
    ReadbackProvenEqual,
    Hold,
}

pub(crate) const fn transition(
    state: IsolationState,
    event: IsolationEvent,
) -> Option<IsolationState> {
    use IsolationEvent::{Approve, Hold, ReadbackProvenEqual, WriteAccepted};
    use IsolationState::{Applied, Approved, Eligible, Held, Verified};
    match (state, event) {
        (Verified | Held, _) => None,
        (_, Hold) => Some(Held),
        (Eligible, Approve) => Some(Approved),
        (Approved, WriteAccepted) => Some(Applied),
        (Applied | Approved, ReadbackProvenEqual) => Some(Verified),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const NOW: i64 = 1_000_000;
    const TABLE: &[Proven] = &[Proven {
        vendor: "fixture-vendor",
        model: "fixture-model",
        firmware: "1.0",
        apply_method: "read-modify-write",
        adapter_id: "fixture-adapter",
        vendor_field: "fixture_isolation",
    }];

    fn key() -> TargetKey<'static> {
        TargetKey {
            target_id: 7,
            vendor: "fixture-vendor",
            model: "fixture-model",
            apply_method: "read-modify-write",
            firmware: Some("1.0"),
            firmware_observed_at_ms: Some(NOW - 1_000),
        }
    }
    #[test]
    fn production_table_has_no_unbenchmarked_combinations() {
        assert_eq!(PROVEN, []);
        assert_eq!(assess(&key(), PROVEN, NOW), Err(Gap::UnprovenCombination));
    }

    #[test]
    fn preview_lists_field_and_gap_for_unproven_model() {
        let mut k = key();
        k.model = "other-model";
        let p = preview(&k, TABLE, NOW);
        assert_eq!(p.field, "client_isolation");
        assert_eq!(p.gap, Some(Gap::UnprovenCombination));
        assert!(!p.eligible());
    }

    #[test]
    fn missing_or_stale_firmware_cannot_be_assessed() {
        for (k, reason) in [
            (
                TargetKey {
                    firmware: None,
                    ..key()
                },
                Gap::MissingFirmware,
            ),
            (
                TargetKey {
                    firmware_observed_at_ms: None,
                    ..key()
                },
                Gap::MissingObservationTime,
            ),
            (
                TargetKey {
                    firmware_observed_at_ms: Some(NOW - MAX_FIRMWARE_AGE_MS - 1),
                    ..key()
                },
                Gap::StaleFirmware,
            ),
        ] {
            assert_eq!(assess(&k, TABLE, NOW), Err(reason));
        }
    }

    #[test]
    fn proven_combination_builds_only_the_named_vendor_patch() {
        let proven = assess(&key(), TABLE, NOW).expect("fixture is proven");
        assert_eq!(
            proven.plan(true),
            WritePlan {
                adapter_id: "fixture-adapter",
                vendor_field: "fixture_isolation",
                desired: true,
            }
        );
    }

    #[test]
    fn invalid_transitions_fail_closed() {
        use IsolationEvent::*;
        use IsolationState::*;
        assert_eq!(transition(Eligible, Approve), Some(Approved));
        assert_eq!(transition(Approved, WriteAccepted), Some(Applied));
        assert_eq!(transition(Applied, ReadbackProvenEqual), Some(Verified));
        assert_eq!(transition(Eligible, WriteAccepted), None);
        assert_eq!(transition(Verified, Hold), None);
        assert_eq!(transition(Held, Approve), None);
    }
}
