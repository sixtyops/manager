//! AP-name and association presets: validation plus a pure preview diff.
//! Consumes B8b (`crate::auth::standards::capability`) schema and assessment
//! gaps. No database, HTTP, executor or device access in this module.
#![cfg_attr(
    not(test),
    expect(dead_code, reason = "integrator wires presets to preview")
)]

use std::collections::{BTreeMap, BTreeSet};

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use thiserror::Error;

use crate::auth::standards::capability::{self, Assessment, Gap};

#[cfg(test)]
mod tests;

/// Approved association choices. Wire names match B8b association modes.
#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum AssociationMode {
    Locked,
    RoamWithPriority,
    RoamWithPrioritizedFallback,
}

impl AssociationMode {
    fn wire(self) -> &'static str {
        match self {
            Self::Locked => "locked",
            Self::RoamWithPriority => "roam_with_priority",
            Self::RoamWithPrioritizedFallback => "roam_with_prioritized_fallback",
        }
    }
    fn count_ok(self, count: usize) -> bool {
        match self {
            Self::Locked => count == 1,
            Self::RoamWithPriority => count > 0,
            Self::RoamWithPrioritizedFallback => count > 1,
        }
    }
}

/// Value-free validation failures; never carry AP names or references.
#[derive(Debug, Error, Eq, PartialEq)]
pub enum PresetError {
    #[error("Check the preset identifier.")]
    InvalidId,
    #[error("Check a direction name.")]
    InvalidDirection,
    #[error("Submit at least one direction with AP names.")]
    EmptyDirections,
    #[error("Check the AP names for a direction.")]
    InvalidApNames,
    #[error("AP names must be distinct across a preset.")]
    DuplicateApName,
    #[error("Check the AP count for the association mode.")]
    InvalidModeCount,
    #[error("The selected direction is not in the preset.")]
    UnknownDirection,
}

/// A named direction and its ordered AP names, plus the chosen mode.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Preset {
    pub id: String,
    /// Direction label -> ordered, distinct AP names.
    pub ap_names_by_direction: BTreeMap<String, Vec<String>>,
    pub association_mode: AssociationMode,
}

fn token(value: &str) -> bool {
    !value.is_empty()
        && value.len() <= 63
        && !value.chars().any(|c| c.is_whitespace() || c.is_control())
}

impl Preset {
    /// # Errors
    /// Returns a value-free error when the preset fields are invalid.
    pub fn validate(&self) -> Result<(), PresetError> {
        if !token(&self.id) {
            return Err(PresetError::InvalidId);
        }
        if self.ap_names_by_direction.is_empty() {
            return Err(PresetError::EmptyDirections);
        }
        let mut seen = BTreeSet::new();
        for (direction, names) in &self.ap_names_by_direction {
            if !token(direction) {
                return Err(PresetError::InvalidDirection);
            }
            if names.is_empty() || names.iter().any(|n| !token(n)) {
                return Err(PresetError::InvalidApNames);
            }
            for name in names {
                if !seen.insert(name) {
                    return Err(PresetError::DuplicateApName);
                }
            }
        }
        Ok(())
    }

    /// # Errors
    /// Returns an error when the preset or direction is invalid.
    pub fn access_points(&self, direction: &str) -> Result<&[String], PresetError> {
        self.validate()?;
        self.ap_names_by_direction
            .get(direction)
            .filter(|names| self.association_mode.count_ok(names.len()))
            .map(Vec::as_slice)
            .ok_or(if self.ap_names_by_direction.contains_key(direction) {
                PresetError::InvalidModeCount
            } else {
                PresetError::UnknownDirection
            })
    }

    /// Rendered B8b `association` field value for one direction.
    ///
    /// # Errors
    /// Returns an error when the preset or direction is invalid.
    pub fn render(&self, direction: &str) -> Result<Value, PresetError> {
        let names = self.access_points(direction)?;
        let value = json!({"mode": self.association_mode.wire(), "access_points": names});
        // B8b schema is the contract; a mismatch is a render failure, not a panic.
        capability::schema::Draft::standard(&json!({"association": value}))
            .map_err(|_| PresetError::InvalidModeCount)?;
        Ok(value)
    }
}

/// The exact target a gap is reported against. Contains no secrets.
#[derive(Clone, Debug, Eq, PartialEq, Serialize)]
pub struct Target {
    pub vendor: String,
    pub model: String,
    pub firmware: String,
    pub role: String,
    pub apply_method: String,
}

/// Per-model/firmware evidence for one mode, derived from B8b by the caller.
#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Evidence {
    Proven,
    Unsupported,
    Unknown,
}

/// Evidence closure: injected so shipped (empty) evidence never renders.
#[must_use]
pub fn no_evidence(_mode: AssociationMode, _target: &Target) -> Evidence {
    Evidence::Unknown
}

/// Map a B8b assessment onto preset evidence.
#[must_use]
pub fn evidence_from_assessment(assessment: &Assessment) -> Evidence {
    if assessment.gaps.contains(&Gap::UnsupportedAssociationMode) {
        return Evidence::Unsupported;
    }
    if assessment.gaps.iter().any(|g| {
        matches!(
            g,
            Gap::UnknownAssociationMode | Gap::MissingProfile | Gap::InvalidProfile
        )
    }) || assessment.class == capability::ChangeClass::Unknown
    {
        return Evidence::Unknown;
    }
    Evidence::Proven
}

/// Vendor-approved choices, before evidence. Unknown vendors offer nothing.
#[must_use]
pub fn offered_modes(vendor: &str) -> &'static [AssociationMode] {
    match vendor.trim().to_ascii_lowercase().as_str() {
        "tachyon" => &[AssociationMode::Locked, AssociationMode::RoamWithPriority],
        "cambium" => &[
            AssociationMode::Locked,
            AssociationMode::RoamWithPrioritizedFallback,
        ],
        "wave" => &[AssociationMode::Locked],
        _ => &[],
    }
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum PresetState {
    Rendered,
    Unsupported,
    Unknown,
}

/// Value-free preview gaps for the exact target model and firmware.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum PresetGap {
    UnknownVendor,
    VendorModeNotOffered,
    UnsupportedEvidence,
    UnknownEvidence,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize)]
pub struct Preview {
    pub preset_id: String,
    pub target: Target,
    pub direction: String,
    pub mode: AssociationMode,
    pub state: PresetState,
    pub gaps: Vec<PresetGap>,
    /// Rendered `association` value; present only when `Rendered`.
    pub rendered_association: Option<Value>,
    /// Current `association` value from the caller, if any.
    pub before: Option<Value>,
    /// Equal to `rendered_association`; `None` unless rendered.
    pub after: Option<Value>,
}

/// Pure preview: repeating it changes no state and returns an equal result.
///
/// # Errors
/// Returns an error when preset validation or rendering fails.
pub fn preview(
    preset: &Preset,
    direction: &str,
    target: &Target,
    current: Option<&Value>,
    evidence: impl Fn(AssociationMode, &Target) -> Evidence,
) -> Result<Preview, PresetError> {
    let mode = preset.association_mode;
    let before = current.and_then(|v| v.get("association")).cloned();
    let base = Preview {
        preset_id: preset.id.clone(),
        target: target.clone(),
        direction: direction.into(),
        mode,
        state: PresetState::Unknown,
        gaps: Vec::new(),
        rendered_association: None,
        before,
        after: None,
    };
    // Validation first: an invalid preset renders nothing for any target.
    let rendered = preset.render(direction)?;
    if offered_modes(&target.vendor).is_empty() {
        return Ok(Preview {
            state: PresetState::Unknown,
            gaps: vec![PresetGap::UnknownVendor],
            ..base
        });
    }
    if !offered_modes(&target.vendor).contains(&mode) {
        return Ok(Preview {
            state: PresetState::Unsupported,
            gaps: vec![PresetGap::VendorModeNotOffered],
            ..base
        });
    }
    let event = preview_event(&preset.id);
    tracing::info!(preset_id = event.preset_id, "standard.previewed");
    Ok(match evidence(mode, target) {
        Evidence::Proven => Preview {
            state: PresetState::Rendered,
            rendered_association: Some(rendered.clone()),
            after: Some(rendered),
            ..base
        },
        Evidence::Unsupported => Preview {
            state: PresetState::Unsupported,
            gaps: vec![PresetGap::UnsupportedEvidence],
            ..base
        },
        Evidence::Unknown => Preview {
            gaps: vec![PresetGap::UnknownEvidence],
            ..base
        },
    })
}

/// One vendor-approved association choice for an exact target, with the
/// injected evidence for that choice preserved. Non-proven choices carry a
/// value-free gap reason and no rendered value.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize)]
pub struct OfferedChoice {
    pub mode: AssociationMode,
    pub evidence: Evidence,
    pub state: PresetState,
    /// `Some` only when `evidence` is not `Proven`.
    pub gap: Option<PresetGap>,
}

/// Every vendor-approved association choice for the exact `target`, in
/// `offered_modes` order. The evidence closure is called once per offered
/// mode with `target` unchanged, so evidence stays bound to that exact
/// vendor, model, firmware, role and apply method.
#[must_use]
pub fn offered_choices(
    target: &Target,
    evidence: impl Fn(AssociationMode, &Target) -> Evidence,
) -> Vec<OfferedChoice> {
    offered_modes(&target.vendor)
        .iter()
        .map(|&mode| {
            let evidence = evidence(mode, target);
            let (state, gap) = match evidence {
                Evidence::Proven => (PresetState::Rendered, None),
                Evidence::Unsupported => (
                    PresetState::Unsupported,
                    Some(PresetGap::UnsupportedEvidence),
                ),
                Evidence::Unknown => (PresetState::Unknown, Some(PresetGap::UnknownEvidence)),
            };
            OfferedChoice {
                mode,
                evidence,
                state,
                gap,
            }
        })
        .collect()
}

/// Offered modes for a target, each with its evidence state. Only proven
/// choices are offered for rendering; see [`offered_choices`] for every
/// vendor-approved choice, including non-proven ones.
pub fn offers(
    target: &Target,
    evidence: impl Fn(AssociationMode, &Target) -> Evidence,
) -> Vec<(AssociationMode, PresetState)> {
    offered_choices(target, evidence)
        .into_iter()
        .filter(|choice| choice.evidence == Evidence::Proven)
        .map(|choice| (choice.mode, choice.state))
        .collect()
}

/// Value-free fields for the preview event.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct PreviewEventFields<'a> {
    pub preset_id: &'a str,
}

/// Return preview event fields without AP names or credentials.
#[must_use]
pub fn preview_event(preset_id: &str) -> PreviewEventFields<'_> {
    PreviewEventFields { preset_id }
}
