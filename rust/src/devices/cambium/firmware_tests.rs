use serde_json::{Map, json};

use super::{
    APPROVED, BankVerdict, Banks, BenchApproval, Capability, HoldReason, Path, Reply, StageVerdict,
    UncertainAction, Version, approved_path, bank_event, classify_stage, on_uncertain_activation,
    parse_banks, select_path, verify_banks,
};

const APPROVAL: BenchApproval = BenchApproval {
    model: "ePMP 4600",
    running_version: "5.10.4",
    target_version: "5.11.1",
    path: Path::LegacyUpload,
    second_pass: true,
};

fn props(running: &str, inactive: Option<&str>) -> Map<String, serde_json::Value> {
    let mut map = Map::new();
    map.insert("cambiumCurrentuImageVersion".into(), json!(running));
    if let Some(inactive) = inactive {
        map.insert("cambiumCurrentuImageIVersion".into(), json!(inactive));
    }
    map
}

#[test]
fn old_path_before_511() {
    assert_eq!(
        select_path("5.10.4", Capability::Unverified),
        Ok(Path::LegacyUpload)
    );
}

#[test]
fn new_path_requires_verified_capability() {
    assert_eq!(
        select_path("5.11.1", Capability::Unverified),
        Err(HoldReason::UnverifiedCapability)
    );
    assert_eq!(
        select_path("5.11.0", Capability::ExplicitTriggerVerified),
        Ok(Path::UploadThenTrigger)
    );
    assert_eq!(
        select_path("unknown", Capability::ExplicitTriggerVerified),
        Err(HoldReason::UnknownRunningVersion)
    );
    assert_eq!(Version::parse("5.11"), None);
}

#[test]
fn no_bench_evidence_fails_closed() {
    assert_eq!(APPROVED, []);
    assert_eq!(
        approved_path(
            APPROVED,
            "ePMP 4600",
            "5.11.0",
            "5.11.1",
            Capability::ExplicitTriggerVerified
        ),
        Err(HoldReason::NoBenchEvidence)
    );
    assert_eq!(
        approved_path(
            &[APPROVAL],
            "ePMP 4616",
            "5.10.4",
            "5.11.1",
            Capability::Unverified
        ),
        Err(HoldReason::NoBenchEvidence)
    );
    assert_eq!(
        approved_path(
            &[APPROVAL],
            "ePMP 4600",
            "5.10.4",
            "5.11.1",
            Capability::Unverified
        ),
        Ok(Path::LegacyUpload)
    );
}

#[test]
fn stage_requires_http_app_and_ready() {
    let ready = Reply::Answered {
        http_ok: true,
        app_success: true,
        status: Some(7),
    };
    assert_eq!(classify_stage(ready), StageVerdict::Ready);
    for reply in [
        Reply::Answered {
            http_ok: false,
            app_success: true,
            status: Some(7),
        },
        Reply::Answered {
            http_ok: true,
            app_success: false,
            status: Some(7),
        },
    ] {
        assert_eq!(classify_stage(reply), StageVerdict::Failed);
    }
    assert_eq!(classify_stage(Reply::Lost), StageVerdict::Uncertain);
    assert_eq!(
        classify_stage(Reply::Answered {
            http_ok: true,
            app_success: true,
            status: Some(0)
        }),
        StageVerdict::InProgress
    );
    assert_eq!(
        classify_stage(Reply::Answered {
            http_ok: true,
            app_success: true,
            status: None
        }),
        StageVerdict::Uncertain
    );
}

#[test]
fn bank_swap_succeeds_and_unknown_inactive_holds() {
    let swapped = Banks {
        running_version: "5.11.1".into(),
        inactive_version: Some("5.10.4".into()),
    };
    assert_eq!(
        verify_banks(&swapped, "5.10.4", "5.11.1", false),
        BankVerdict::Succeeded
    );
    assert_eq!(bank_event(&swapped)["inactive_version"], json!("5.10.4"));
    let unknown = Banks {
        inactive_version: None,
        ..swapped.clone()
    };
    expand_unknown(&unknown);
    assert_eq!(
        verify_banks(&unknown, "5.10.4", "5.11.1", true),
        BankVerdict::Held(HoldReason::UnknownInactiveBank)
    );
}

fn expand_unknown(banks: &Banks) {
    assert_eq!(bank_event(banks)["running_version"], json!("5.11.1"));
    assert!(bank_event(banks)["inactive_version"].is_null());
}

#[test]
fn ready_without_approved_version_stays_held() {
    let banks = Banks {
        running_version: "5.10.4".into(),
        inactive_version: Some("5.9.0".into()),
    };
    assert_eq!(
        verify_banks(&banks, "5.10.4", "5.11.1", true),
        BankVerdict::Held(HoldReason::RunningNotTarget)
    );
}

#[test]
fn second_pass_only_when_policy_and_fresh_state_prove_it() {
    let staged = Banks {
        running_version: "5.10.4".into(),
        inactive_version: Some("5.11.1".into()),
    };
    assert_eq!(
        verify_banks(&staged, "5.10.4", "5.11.1", true),
        BankVerdict::SecondPassApproved
    );
    assert_eq!(
        verify_banks(&staged, "5.10.4", "5.11.1", false),
        BankVerdict::SecondPassNotApproved
    );
}

#[test]
fn uncertain_activation_never_switches_path() {
    let staged = Banks {
        running_version: "5.11.0".into(),
        inactive_version: Some("5.11.1".into()),
    };
    assert_eq!(
        on_uncertain_activation(
            Path::UploadThenTrigger,
            true,
            true,
            Some(&staged),
            "5.11.0",
            "5.11.1"
        ),
        UncertainAction::ProceedFromFreshState
    );
    assert_eq!(
        on_uncertain_activation(
            Path::UploadThenTrigger,
            true,
            true,
            None,
            "5.11.0",
            "5.11.1"
        ),
        UncertainAction::Hold(HoldReason::UncertainOutcome)
    );
    assert_eq!(
        on_uncertain_activation(
            Path::UploadThenTrigger,
            false,
            true,
            Some(&staged),
            "5.11.0",
            "5.11.1"
        ),
        UncertainAction::Hold(HoldReason::UncertainOutcome)
    );
}

#[test]
fn banks_are_read_separately() {
    let banks = parse_banks(&props("5.11.0", Some("5.10.4"))).unwrap();
    assert_eq!(banks.running_version, "5.11.0");
    assert_eq!(banks.inactive_version.as_deref(), Some("5.10.4"));
    let banks = parse_banks(&props("5.11.0", None)).unwrap();
    assert_eq!(banks.inactive_version, None);
    assert_eq!(parse_banks(&props("junk", None)), None);
}
