use super::*;
use crate::config_preview::plan::{Impact, Target};

#[test]
fn approved_revision_holds_on_changed_scope_class_or_inputs() {
    let draft: Request = serde_json::from_value(json!({
        "scope": {"level":"ap", "id":"12"}, "apply_method": "live",
        "standard": {"channel": 11},
    }))
    .unwrap();
    let target = Target {
        device_id: 12,
        vendor: "fixture".into(),
        model: "ap".into(),
        firmware: Some("1.0".into()),
        apply_method: "live".into(),
        class: ChangeClass::BriefCpeDrop,
        held: false,
        scopes: [
            None,
            None,
            None,
            Some("4".into()),
            None,
            Some("12".into()),
            None,
        ],
        revisions: vec![(42, 1)],
    };
    let mut plan = Plan {
        targets: vec![target],
        gaps: vec![],
        impact: Impact::default(),
    };
    let window = (
        json!({"start_date": "1970-01-01", "cutoff_utc_ms": 1000}),
        BTreeMap::new(),
    );
    let approved = revision(&draft, &plan, &window, 5).unwrap();
    let check = |plan: &Plan, now| revalidate(Some(&approved), &draft, plan, &window, 5, now);
    assert!(check(&plan, Timestamp::UNIX_EPOCH).is_ok());
    assert!(matches!(
        check(&plan, Timestamp::from_millisecond(1000).unwrap()),
        Err(Error::Stale)
    ));

    plan.targets[0].firmware = Some("2.0".into());
    assert!(matches!(
        check(&plan, Timestamp::UNIX_EPOCH),
        Err(Error::Stale)
    ));
    plan.targets[0].firmware = Some("1.0".into());
    plan.targets[0].revisions[0].1 += 1;
    assert!(matches!(
        check(&plan, Timestamp::UNIX_EPOCH),
        Err(Error::Stale)
    ));
    plan.targets[0].revisions[0].1 -= 1;
    plan.targets[0].scopes[5] = Some("13".into());
    assert!(matches!(
        check(&plan, Timestamp::UNIX_EPOCH),
        Err(Error::Stale)
    ));
    plan.targets[0].scopes[5] = Some("12".into());
    plan.targets[0].class = ChangeClass::Unknown;
    assert!(matches!(
        check(&plan, Timestamp::UNIX_EPOCH),
        Err(Error::Unknown)
    ));
    plan.targets[0].class = ChangeClass::Safe;
    plan.gaps.push(json!("missing_profile"));
    assert!(matches!(
        check(&plan, Timestamp::UNIX_EPOCH),
        Err(Error::Unknown)
    ));
}
