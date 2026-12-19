use serde_json::{Map, json};

use super::{
    APPROVED, BankSession, BankVerdict, Banks, BenchApproval, Capability, FreshBanks, HoldReason,
    Path, Reply, StageVerdict, UncertainAction, approved_path, bank_event, classify_stage,
    may_reboot, on_uncertain_activation, parse_banks, read_banks, select_path, trigger_decision,
    verify_banks,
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

fn fresh_banks(running: &str, inactive: Option<&str>) -> FreshBanks {
    read_banks(
        &props(running, inactive),
        BankSession::FreshAuthenticatedAfterReboot,
    )
    .unwrap()
}

#[test]
fn old_path_before_511() {
    assert_eq!(
        select_path("5.10.4", Capability::Unverified),
        Ok(Path::LegacyUpload)
    );
}

#[test]
fn legacy_path_accepts_sta_suffix_but_approval_requires_exact_version() {
    let approved = BenchApproval {
        model: "ePMP AC",
        running_version: "4.6.2STA",
        target_version: "5.11.1",
        path: Path::LegacyUpload,
        second_pass: false,
    };
    assert_eq!(
        approved_path(
            std::slice::from_ref(&approved),
            "ePMP AC",
            "4.6.2STA",
            "5.11.1",
            Capability::Unverified
        ),
        Ok(Path::LegacyUpload)
    );
    assert_eq!(
        approved_path(
            &[approved],
            "ePMP AC",
            "4.6.2",
            "5.11.1",
            Capability::Unverified
        ),
        Err(HoldReason::NoBenchEvidence)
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
    assert_eq!(
        select_path("5.11", Capability::Unverified),
        Err(HoldReason::UnverifiedCapability)
    );
    assert_eq!(
        select_path("5.11", Capability::ExplicitTriggerVerified),
        Ok(Path::UploadThenTrigger)
    );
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
fn trigger_and_reboot_decisions_gate_each_write_boundary() {
    let ready = Reply::Answered {
        http_ok: true,
        app_success: true,
        status: Some(7),
    };
    assert_eq!(
        trigger_decision(Path::UploadThenTrigger, ready),
        super::TriggerDecision::Dispatch
    );
    assert_eq!(
        trigger_decision(Path::LegacyUpload, ready),
        super::TriggerDecision::NotRequired
    );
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
        Reply::Answered {
            http_ok: true,
            app_success: true,
            status: Some(6),
        },
        Reply::Lost,
    ] {
        assert_eq!(
            trigger_decision(Path::UploadThenTrigger, reply),
            super::TriggerDecision::Hold
        );
        assert!(!may_reboot(reply));
    }
    assert!(may_reboot(ready));
}

#[test]
fn bank_swap_succeeds_and_unknown_inactive_holds() {
    let swapped = fresh_banks("5.11.1", Some("5.10.4"));
    assert_eq!(
        verify_banks(&swapped, &[APPROVAL], "ePMP 4600", "5.10.4", "5.11.1"),
        BankVerdict::Succeeded
    );
    assert_eq!(bank_event(&swapped.0)["inactive_version"], json!("5.10.4"));
    let unknown = fresh_banks("5.11.1", None);
    expand_unknown(&unknown);
    assert_eq!(
        verify_banks(&unknown, &[APPROVAL], "ePMP 4600", "5.10.4", "5.11.1"),
        BankVerdict::Held(HoldReason::UnknownInactiveBank)
    );
}

fn expand_unknown(banks: &FreshBanks) {
    assert_eq!(bank_event(&banks.0)["running_version"], json!("5.11.1"));
    assert!(bank_event(&banks.0)["inactive_version"].is_null());
}

#[test]
fn ready_without_approved_version_stays_held() {
    let banks = fresh_banks("5.10.4", Some("5.9.0"));
    assert_eq!(
        verify_banks(&banks, &[APPROVAL], "ePMP 4600", "5.10.4", "5.11.1"),
        BankVerdict::Held(HoldReason::RunningNotTarget)
    );
}

#[test]
fn second_pass_only_when_policy_and_fresh_state_prove_it() {
    let staged = fresh_banks("5.10.4", Some("5.11.1"));
    assert_eq!(
        verify_banks(&staged, &[APPROVAL], "ePMP 4600", "5.10.4", "5.11.1"),
        BankVerdict::SecondPassApproved
    );
    assert_eq!(
        verify_banks(&staged, &[], "ePMP 4600", "5.10.4", "5.11.1"),
        BankVerdict::Held(HoldReason::NoBenchEvidence)
    );
    assert_eq!(
        verify_banks(&staged, &[APPROVAL], "ePMP 4600", "5.10.4", "5.11.2"),
        BankVerdict::Held(HoldReason::NoBenchEvidence)
    );
    let wrong = fresh_banks("5.10.4", Some("5.9.0"));
    assert_eq!(
        verify_banks(&wrong, &[APPROVAL], "ePMP 4600", "5.10.4", "5.11.1"),
        BankVerdict::Held(HoldReason::RunningNotTarget)
    );
    assert_eq!(
        verify_banks(
            &staged,
            &[BenchApproval {
                second_pass: false,
                ..APPROVAL
            }],
            "ePMP 4600",
            "5.10.4",
            "5.11.1"
        ),
        BankVerdict::SecondPassNotApproved
    );
}

#[test]
fn bank_reads_reject_stale_pre_reboot_and_failed_auth() {
    let map = props("5.10.4", Some("5.11.1"));
    for (state, reason) in [
        (BankSession::Stale, HoldReason::StaleSession),
        (BankSession::PreReboot, HoldReason::PreRebootSession),
        (
            BankSession::AuthenticationFailed,
            HoldReason::AuthenticationFailed,
        ),
    ] {
        assert_eq!(read_banks(&map, state), Err(reason));
    }
    assert_eq!(
        verify_banks(
            &fresh_banks("5.10.4", Some("5.11.1")),
            &[],
            "ePMP 4600",
            "5.10.4",
            "5.11.1"
        ),
        BankVerdict::Held(HoldReason::NoBenchEvidence)
    );
    assert_eq!(
        read_banks(
            &props("bad", Some("5.11.1")),
            BankSession::FreshAuthenticatedAfterReboot
        ),
        Err(HoldReason::UnknownRunningVersion)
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
