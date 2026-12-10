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
        ntp: None,
        revisions: vec![(42, 1)],
    };
    let mut plan = Plan {
        targets: vec![target],
        gaps: vec![],
        impact: Impact::default(),
        firmware_fresh_until_ms: Some(180_000),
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

async fn open_store() -> (tempfile::TempDir, SecretStore) {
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
    (dir, store)
}

#[tokio::test]
async fn admitted_intent_without_current_envelope_cannot_pass_dispatch_check() {
    let (_dir, store) = open_store().await;
    let now = Timestamp::UNIX_EPOCH;
    let mut tx = store.database.begin_with("BEGIN IMMEDIATE").await.unwrap();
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
            check_permit(&store, &mut tx, id, 1, now, None).await,
            Err(QueueError::TransitionRejected)
        ));
    }
    let attempts: i64 = sqlx::query_scalar("SELECT count(*) FROM config_write_attempts")
        .fetch_one(&mut *tx)
        .await
        .unwrap();
    assert_eq!(attempts, 0);
}

#[tokio::test]
async fn scheduler_permit_rejects_a_stale_assignment_before_dispatch() {
    let (_dir, store) = open_store().await;
    let now = Timestamp::now();
    let mut tx = store.database.begin_with("BEGIN IMMEDIATE").await.unwrap();
    sqlx::raw_sql(
        "INSERT INTO sites (id, name) VALUES (1, 'test');
         INSERT INTO secret_versions VALUES ('fixture', 1, 'verified', 1, 'fixture');",
    )
    .execute(&mut *tx)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO devices (id, ip, site_id, vendor, model, role, secret_id, secret_version,
                              firmware_version, observed_at, measured_status, last_seen_at)
         VALUES (7, '192.0.2.7', 1, 'tachyon', 'TNA-301', 'ap', 'fixture', 1,
                 '1.2.3', ?, 'online', ?)",
    )
    .bind(now.as_second())
    .bind(now.as_second())
    .execute(&mut *tx)
    .await
    .unwrap();
    sqlx::raw_sql(
        "INSERT INTO standard_assignments
            (id, scope_level, scope_id, field, value_json, revision, actor)
         VALUES (3, 'global', 'all', 'ntp', '\"192.0.2.10\"', 4, 'operator');",
    )
    .execute(&mut *tx)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO queue_jobs (id, operation_key, site_id, state, created_at, updated_at)
         VALUES (1, '7:ntp:4', '1', 'claimed', ?, ?)",
    )
    .bind(now.as_millisecond())
    .bind(now.as_millisecond())
    .execute(&mut *tx)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO config_job_admission
            (job_id, actor_id, actor, request_id, intent_digest, intent_json, target_ids)
         VALUES (1, 0, 'scheduler', '7:ntp:4', zeroblob(32), ?, '[7]')",
    )
    .bind(serde_json::json!((7, "ntp", 4, "192.0.2.10", 3)).to_string())
    .execute(&mut *tx)
    .await
    .unwrap();
    let valid = check_permit(&store, &mut tx, 1, 7, now, Some(("1.2.3", "192.0.2.10"))).await;
    assert!(valid.is_ok());
    assert!(matches!(
        check_permit(&store, &mut tx, 1, 7, now, Some(("1.2.3", "192.0.2.11")),).await,
        Err(QueueError::TransitionRejected)
    ));
    sqlx::query("UPDATE config_job_admission SET intent_json = ? WHERE job_id = 1")
        .bind(serde_json::json!((7, "ntp", 5, "192.0.2.10", 3)).to_string())
        .execute(&mut *tx)
        .await
        .unwrap();
    assert!(matches!(
        check_permit(&store, &mut tx, 1, 7, now, Some(("1.2.3", "192.0.2.10")),).await,
        Err(QueueError::TransitionRejected)
    ));
}

async fn seed_applicable_target(store: &SecretStore, admin: &Admin, now: Timestamp) {
    use crate::auth::standards::capability::APPROVAL_FIXTURE_KEY;
    let hour = jiff::tz::TimeZone::UTC.to_datetime(now).hour();
    sqlx::query(
        "INSERT INTO settings (key, value) VALUES
           ('schedule_enabled', 'true'), ('schedule_days', 'mon,tue,wed,thu,fri,sat,sun'),
           ('timezone', 'UTC'), ('schedule_start_hour', ?), ('schedule_end_hour', ?)",
    )
    .bind(((hour + 1) % 24).to_string())
    .bind(((hour + 2) % 24).to_string())
    .execute(&store.database)
    .await
    .unwrap();
    sqlx::raw_sql(
        "INSERT INTO sites (id, name) VALUES (1, 'test');
         INSERT INTO secret_versions VALUES ('radio', 1, 'pending', 1, '');",
    )
    .execute(&store.database)
    .await
    .unwrap();
    sqlx::query("INSERT INTO users VALUES (1, ?, '', 'admin', 1)")
        .bind(admin.username())
        .execute(&store.database)
        .await
        .unwrap();
    sqlx::query(
        "INSERT INTO devices
           (id, ip, site_id, vendor, model, role, secret_id, secret_version,
            firmware_version, last_seen_at)
         VALUES (1, '192.0.2.1', 1, ?, ?, 'ap', 'radio', 1, ?, ?)",
    )
    .bind(APPROVAL_FIXTURE_KEY.vendor)
    .bind(APPROVAL_FIXTURE_KEY.model)
    .bind(APPROVAL_FIXTURE_KEY.firmware)
    .bind(now.as_second())
    .execute(&store.database)
    .await
    .unwrap();
}

#[tokio::test]
async fn approval_proof_stores_versioned_revision_and_one_audit_row() {
    let (_dir, store) = open_store().await;
    let admin = Admin::for_test();
    let now = Timestamp::now();
    seed_applicable_target(&store, &admin, now).await;
    let service = admission::Service::open(&store.database).await.unwrap();
    let state = Service::new(store.clone()).unwrap();
    let draft_json = json!({
        "scope": {"level": "ap", "id": "1"}, "apply_method": "live", "standard": {"channel": 11},
    });
    let draft: Request = serde_json::from_value(draft_json.clone()).unwrap();
    let mut conn = store.database.acquire().await.unwrap();
    let plan = super::super::plan::read(
        &store,
        &mut conn,
        &draft.scope,
        &draft.apply_method,
        draft.fields().unwrap(),
        now,
    )
    .await
    .unwrap();
    assert_eq!(plan.class(), ChangeClass::Safe);
    let window = super::super::window::read(&mut conn, now).await.unwrap();
    let epoch = restore_epoch(&mut conn).await.unwrap();
    drop(conn);
    let expected = revision(&draft, &plan, &window, epoch).unwrap();

    let submit = |proof| async {
        let mut headers = HeaderMap::new();
        headers.insert("idempotency-key", "approval-fixture".parse().unwrap());
        approve(
            State(state.clone()),
            Extension(service.clone()),
            Extension(admin.clone()),
            headers,
            Ok(Json(Submission {
                draft: serde_json::from_value(draft_json.clone()).unwrap(),
                proof,
            })),
        )
        .await
    };
    let wrong_actor = state
        .proof("other-admin", &draft, &plan, &window, epoch)
        .unwrap();
    assert!(matches!(submit(wrong_actor).await, Err(Error::Stale)));
    let proof = state
        .proof(admin.username(), &draft, &plan, &window, epoch)
        .unwrap();
    assert!(proof.is_some());
    let (status, Json(response)) = submit(proof.clone()).await.unwrap();
    assert_eq!(status, StatusCode::ACCEPTED);
    let id = response["job_id"].as_i64().unwrap();
    assert_eq!(submit(proof).await.unwrap().1.0, response);

    let (intent, targets): (String, String) =
        sqlx::query_as("SELECT intent_json, target_ids FROM config_job_admission WHERE job_id = ?")
            .bind(id)
            .fetch_one(&store.database)
            .await
            .unwrap();
    let envelope = ApprovalEnvelope::decode(&intent).unwrap();
    assert_eq!(envelope.v, APPROVAL_VERSION);
    assert_eq!(serde_json::to_value(envelope.draft).unwrap(), draft_json);
    assert_eq!(envelope.approved_revision.draft, expected.draft);
    assert_eq!(envelope.approved_revision.plan, expected.plan);
    assert_eq!(envelope.approved_revision.cutoff, expected.cutoff);
    assert_eq!(targets, "[1]");

    let rows: Vec<(String, String, String)> = sqlx::query_as(
        "SELECT actor, target, detail_json FROM audit_events WHERE action = 'write'",
    )
    .fetch_all(&store.database)
    .await
    .unwrap();
    assert_eq!(
        rows,
        [(
            admin.username().into(),
            id.to_string(),
            r#"{"result":"accepted"}"#.into()
        )]
    );
}

pub(crate) async fn approve_fixture_job(store: &SecretStore, job: i64, now_ms: i64) {
    use crate::auth::standards::capability::APPROVAL_FIXTURE_KEY;

    let now = Timestamp::from_millisecond(now_ms).unwrap();
    let mut tx = store.database.begin_with("BEGIN IMMEDIATE").await.unwrap();
    let site: String = sqlx::query_scalar("SELECT site_id FROM queue_jobs WHERE id = ?")
        .bind(job)
        .fetch_one(&mut *tx)
        .await
        .unwrap();
    sqlx::query(
        "UPDATE devices SET vendor = ?, model = ?, firmware_version = ?, last_seen_at = ?
         WHERE site_id = ?",
    )
    .bind(APPROVAL_FIXTURE_KEY.vendor)
    .bind(APPROVAL_FIXTURE_KEY.model)
    .bind(APPROVAL_FIXTURE_KEY.firmware)
    .bind(now.as_second())
    .bind(&site)
    .execute(&mut *tx)
    .await
    .unwrap();

    let draft: Request = serde_json::from_value(json!({
        "scope": {"level": "site", "id": site},
        "apply_method": APPROVAL_FIXTURE_KEY.apply_method,
        "standard": {"channel": 11},
    }))
    .unwrap();
    let plan = super::super::plan::read(
        store,
        &mut tx,
        &draft.scope,
        &draft.apply_method,
        draft.fields().unwrap(),
        now,
    )
    .await
    .unwrap();
    let window = super::super::window::read(&mut tx, now).await.unwrap();
    let epoch = restore_epoch(&mut tx).await.unwrap();
    let envelope = ApprovalEnvelope {
        v: APPROVAL_VERSION,
        approved_revision: revision(&draft, &plan, &window, epoch).unwrap(),
        draft,
    };
    sqlx::query("UPDATE config_job_admission SET intent_json = ? WHERE job_id = ?")
        .bind(serde_json::to_string(&envelope).unwrap())
        .bind(job)
        .execute(&mut *tx)
        .await
        .unwrap();
    tx.commit().await.unwrap();
}
