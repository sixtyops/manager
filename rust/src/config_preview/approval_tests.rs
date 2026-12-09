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
        revalidate(
            Some(&approved),
            &draft,
            &plan,
            &window,
            6,
            Timestamp::UNIX_EPOCH
        ),
        Err(Error::Stale)
    ));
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

#[tokio::test]
async fn admitted_intent_without_current_envelope_cannot_pass_dispatch_check() {
    let dir = tempfile::tempdir().unwrap();
    let db = crate::bootstrap::storage::Database::open(&dir.path().join("data/manager.db"))
        .await
        .unwrap();
    let store = SecretStore::open(
        db.pool().clone(),
        dir.path().join("keys"),
        dir.path().join("backups"),
    )
    .await
    .unwrap();
    let now = Timestamp::UNIX_EPOCH;
    let mut tx = db.pool().begin_with("BEGIN IMMEDIATE").await.unwrap();
    let draft: Request = serde_json::from_value(json!({
        "scope": {"level": "ap", "id": "1"}, "apply_method": "live", "standard": {"channel": 11},
    }))
    .unwrap();
    let mut envelope = ApprovalEnvelope {
        v: APPROVAL_VERSION,
        draft,
        approved_revision: Revision {
            draft: [0; 32],
            plan: [0; 32],
            cutoff: 300_000,
        },
    };
    assert!(ApprovalEnvelope::decode(&serde_json::to_string(&envelope).unwrap()).is_ok());
    envelope.v += 1;
    assert!(matches!(
        ApprovalEnvelope::decode(&serde_json::to_string(&envelope).unwrap()),
        Err(QueueError::TransitionRejected)
    ));
    for (request, intent) in [
        (
            "device",
            json!({"device_id": "1", "changes": {"channel": 11}}),
        ),
        ("site", json!({"site_id": "1", "stages": ["site"]})),
        ("unsupported", serde_json::to_value(envelope).unwrap()),
    ] {
        let id = Queue::<ClaimWriter>::insert_admitted(&mut tx, request, "1", now.as_millisecond())
            .await
            .unwrap();
        sqlx::query(
            "INSERT INTO config_job_admission
            (job_id, actor_id, actor, request_id, intent_digest, intent_json, target_ids)
            VALUES (?, 1, 'fixture', ?, X'01', ?, '[1]')",
        )
        .bind(id)
        .bind(request)
        .bind(intent.to_string())
        .execute(&mut *tx)
        .await
        .unwrap();
        assert!(matches!(
            check_permit(&store, &mut tx, id, 1, now).await,
            Err(QueueError::TransitionRejected)
        ));
    }
    let attempts: i64 = sqlx::query_scalar("SELECT count(*) FROM config_write_attempts")
        .fetch_one(&mut *tx)
        .await
        .unwrap();
    assert_eq!(attempts, 0);
}
