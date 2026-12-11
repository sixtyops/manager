use serde_json::json;

use super::*;
use crate::auth::standards::capability::{Assessment, ChangeClass, Gap};

fn target(vendor: &str) -> Target {
    Target {
        vendor: vendor.into(),
        model: "Fixture-1".into(),
        firmware: "1.2.3".into(),
        role: "cpe".into(),
        apply_method: "live".into(),
    }
}
fn proven(_: AssociationMode, _: &Target) -> Evidence {
    Evidence::Proven
}
fn exact_target(vendor: &str) -> Target {
    Target {
        vendor: vendor.into(),
        model: "Synthetic-Model-X".into(),
        firmware: "9.9.9-synthetic".into(),
        role: "synthetic-role".into(),
        apply_method: "synthetic-apply".into(),
    }
}
fn preset(mode: AssociationMode, names: &[&str]) -> Preset {
    Preset {
        id: "preset-1".into(),
        ap_names_by_direction: [(
            "north".into(),
            names.iter().map(std::string::ToString::to_string).collect(),
        )]
        .into(),
        association_mode: mode,
    }
}

#[test]
fn fixtures_parse_and_validate() {
    for (raw, mode) in [
        (
            include_str!("fixtures/tachyon_locked.json"),
            AssociationMode::Locked,
        ),
        (
            include_str!("fixtures/cambium_fallback.json"),
            AssociationMode::RoamWithPrioritizedFallback,
        ),
        (
            include_str!("fixtures/wave_locked.json"),
            AssociationMode::Locked,
        ),
    ] {
        let p: Preset = serde_json::from_str(raw).expect("fixture parses");
        assert_eq!(p.validate(), Ok(()));
        assert_eq!(p.association_mode, mode);
    }
}

#[test]
fn validation_rules() {
    assert_eq!(
        preset(AssociationMode::Locked, &["AP-1"]).validate(),
        Ok(())
    );
    let mut p = preset(AssociationMode::Locked, &["AP-1"]);
    p.id = "bad id".into();
    assert_eq!(p.validate(), Err(PresetError::InvalidId));
    let mut p = preset(AssociationMode::Locked, &["AP-1"]);
    p.ap_names_by_direction.clear();
    assert_eq!(p.validate(), Err(PresetError::EmptyDirections));
    let mut p = preset(AssociationMode::Locked, &["AP-1"]);
    p.ap_names_by_direction = [("bad dir".into(), vec!["AP-1".into()])].into();
    assert_eq!(p.validate(), Err(PresetError::InvalidDirection));
    assert_eq!(
        preset(AssociationMode::Locked, &[]).validate(),
        Err(PresetError::InvalidApNames)
    );
    assert_eq!(
        preset(AssociationMode::Locked, &["bad name"]).validate(),
        Err(PresetError::InvalidApNames)
    );
    assert_eq!(
        preset(AssociationMode::Locked, &["AP-1", "AP-1"]).validate(),
        Err(PresetError::DuplicateApName)
    );
    let mut p = preset(AssociationMode::Locked, &["AP-1"]);
    p.ap_names_by_direction
        .insert("south".into(), vec!["AP-1".into()]);
    assert_eq!(p.validate(), Err(PresetError::DuplicateApName));
    assert_eq!(
        preset(AssociationMode::Locked, &["AP-1"]).access_points("east"),
        Err(PresetError::UnknownDirection)
    );
}

#[test]
fn mode_count_rules_match_b8b() {
    assert_eq!(
        preset(AssociationMode::Locked, &["A", "B"]).render("north"),
        Err(PresetError::InvalidModeCount)
    );
    assert!(
        preset(AssociationMode::RoamWithPriority, &["A"])
            .render("north")
            .is_ok()
    );
    assert_eq!(
        preset(AssociationMode::RoamWithPrioritizedFallback, &["A"]).render("north"),
        Err(PresetError::InvalidModeCount)
    );
    assert!(
        preset(AssociationMode::RoamWithPrioritizedFallback, &["A", "B"])
            .render("north")
            .is_ok()
    );
}

#[test]
fn vendor_matrix_gates_modes() {
    let wave = preset(AssociationMode::RoamWithPriority, &["A", "B"]);
    let p = preview(&wave, "north", &target("wave"), None, proven).expect("preview");
    assert_eq!(
        (p.state, p.gaps.as_slice()),
        (
            PresetState::Unsupported,
            &[PresetGap::VendorModeNotOffered][..]
        )
    );
    let unknown = preview(
        &preset(AssociationMode::Locked, &["A"]),
        "north",
        &target("other"),
        None,
        proven,
    )
    .expect("preview");
    assert_eq!(
        (unknown.state, unknown.gaps.as_slice()),
        (PresetState::Unknown, &[PresetGap::UnknownVendor][..])
    );
    assert_eq!(
        offers(&target("Tachyon"), proven),
        vec![
            (AssociationMode::Locked, PresetState::Rendered),
            (AssociationMode::RoamWithPriority, PresetState::Rendered)
        ]
    );
    assert_eq!(
        offers(&target("wave"), proven),
        vec![(AssociationMode::Locked, PresetState::Rendered)]
    );
}

#[test]
fn offers_omit_unknown_evidence() {
    let offers = offers(&target("tachyon"), |mode, _| match mode {
        AssociationMode::Locked => Evidence::Unknown,
        AssociationMode::RoamWithPriority | AssociationMode::RoamWithPrioritizedFallback => {
            Evidence::Proven
        }
    });

    assert_eq!(
        offers,
        vec![(AssociationMode::RoamWithPriority, PresetState::Rendered)]
    );
}

#[test]
fn offers_omit_unsupported_evidence() {
    let offers = offers(&target("tachyon"), |mode, _| match mode {
        AssociationMode::Locked => Evidence::Unsupported,
        AssociationMode::RoamWithPriority | AssociationMode::RoamWithPrioritizedFallback => {
            Evidence::Proven
        }
    });

    assert_eq!(
        offers,
        vec![(AssociationMode::RoamWithPriority, PresetState::Rendered)]
    );
}

#[test]
fn offered_choices_expose_every_approved_choice_with_gaps() {
    let choices = offered_choices(&exact_target("tachyon"), |mode, _| match mode {
        AssociationMode::Locked => Evidence::Unsupported,
        AssociationMode::RoamWithPriority => Evidence::Proven,
        AssociationMode::RoamWithPrioritizedFallback => Evidence::Unknown,
    });
    assert_eq!(
        choices,
        vec![
            OfferedChoice {
                mode: AssociationMode::Locked,
                evidence: Evidence::Unsupported,
                state: PresetState::Unsupported,
                gap: Some(PresetGap::UnsupportedEvidence),
            },
            OfferedChoice {
                mode: AssociationMode::RoamWithPriority,
                evidence: Evidence::Proven,
                state: PresetState::Rendered,
                gap: None,
            },
        ]
    );
    let cambium = offered_choices(&exact_target("Cambium"), |mode, target| {
        assert_eq!(target, &exact_target("Cambium"));
        match mode {
            AssociationMode::Locked => Evidence::Unknown,
            AssociationMode::RoamWithPrioritizedFallback => Evidence::Proven,
            AssociationMode::RoamWithPriority => Evidence::Unsupported,
        }
    });
    assert_eq!(
        cambium,
        vec![
            OfferedChoice {
                mode: AssociationMode::Locked,
                evidence: Evidence::Unknown,
                state: PresetState::Unknown,
                gap: Some(PresetGap::UnknownEvidence),
            },
            OfferedChoice {
                mode: AssociationMode::RoamWithPrioritizedFallback,
                evidence: Evidence::Proven,
                state: PresetState::Rendered,
                gap: None,
            },
        ]
    );
}

#[test]
fn offered_choices_bind_evidence_to_the_exact_target() {
    use std::cell::RefCell;

    let target = exact_target("wave");
    let seen = RefCell::new(Vec::new());
    let choices = offered_choices(&target, |mode, seen_target| {
        seen.borrow_mut()
            .push((mode, seen_target.clone(), seen_target.model.clone()));
        Evidence::Unknown
    });
    assert_eq!(
        choices,
        vec![OfferedChoice {
            mode: AssociationMode::Locked,
            evidence: Evidence::Unknown,
            state: PresetState::Unknown,
            gap: Some(PresetGap::UnknownEvidence),
        }]
    );
    assert_eq!(
        seen.into_inner(),
        vec![(
            AssociationMode::Locked,
            target.clone(),
            "Synthetic-Model-X".to_string()
        )]
    );
    // Repeating the same inputs is deterministic.
    assert_eq!(offered_choices(&target, no_evidence), choices);
}

#[test]
fn offered_choices_empty_for_unknown_vendor_and_value_free() {
    assert_eq!(offered_choices(&exact_target("other"), proven), []);
    assert_eq!(
        offered_choices(&exact_target("wave"), |_, _| Evidence::Unsupported).len(),
        offered_modes("wave").len()
    );
    for choice in offered_choices(&exact_target("tachyon"), no_evidence) {
        let serialized = serde_json::to_string(&choice).expect("choice serializes");
        for label in ["Synthetic-Model-X", "9.9.9-synthetic", "synthetic-role"] {
            assert!(!serialized.contains(label), "choice leaks {label}");
        }
        assert_eq!(choice.gap, Some(PresetGap::UnknownEvidence));
    }
}

#[test]
fn unverified_is_unknown_and_proposes_no_change() {
    let p = preset(AssociationMode::Locked, &["AP-1"]);
    let first = preview(&p, "north", &target("tachyon"), None, no_evidence).expect("preview");
    assert_eq!(
        (first.state, first.rendered_association.clone()),
        (PresetState::Unknown, None)
    );
    assert_eq!(
        first,
        preview(&p, "north", &target("tachyon"), None, no_evidence).expect("preview")
    );
}

#[test]
fn proven_renders_diff_against_current() {
    let current = json!({"association": {"mode": "locked", "access_points": ["OLD"]}});
    let p = preview(
        &preset(AssociationMode::Locked, &["AP-1"]),
        "north",
        &target("cambium"),
        Some(&current),
        proven,
    )
    .expect("preview");
    assert_eq!(p.state, PresetState::Rendered);
    assert_eq!(
        p.after,
        Some(json!({"mode": "locked", "access_points": ["AP-1"]}))
    );
    assert_eq!(
        p.before,
        Some(json!({"mode": "locked", "access_points": ["OLD"]}))
    );
}

#[test]
fn unsupported_evidence_is_unsupported() {
    let p = preview(
        &preset(AssociationMode::Locked, &["A"]),
        "north",
        &target("tachyon"),
        None,
        |_, _| Evidence::Unsupported,
    )
    .expect("preview");
    assert_eq!(
        (p.state, p.gaps.as_slice()),
        (
            PresetState::Unsupported,
            &[PresetGap::UnsupportedEvidence][..]
        )
    );
}

#[test]
fn b8b_assessment_maps_to_evidence() {
    let held = Assessment {
        class: ChangeClass::Unknown,
        gaps: vec![Gap::UnknownAssociationMode],
    };
    assert_eq!(evidence_from_assessment(&held), Evidence::Unknown);
    let bad = Assessment {
        class: ChangeClass::Unknown,
        gaps: vec![Gap::UnsupportedAssociationMode],
    };
    assert_eq!(evidence_from_assessment(&bad), Evidence::Unsupported);
    let ok = Assessment {
        class: ChangeClass::Safe,
        gaps: vec![],
    };
    assert_eq!(evidence_from_assessment(&ok), Evidence::Proven);
}

#[test]
fn preview_event_has_preset_id_and_no_ap_names() {
    let fields = preview_event("preset-1");
    assert_eq!(fields.preset_id, "preset-1");
    assert_eq!(std::mem::size_of_val(&fields), std::mem::size_of::<&str>());
}
