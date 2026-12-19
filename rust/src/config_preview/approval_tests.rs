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
        patch_digest: digest(&json!({"channel":11})),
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

    plan.targets[0].patch_digest[0] ^= 1;
    assert!(matches!(
        check(&plan, Timestamp::UNIX_EPOCH),
        Err(Error::Stale)
    ));
    plan.targets[0].patch_digest[0] ^= 1;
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

#[test]
fn window_key_falls_back_to_cutoff_utc_date_and_replay_uses_stored_key() {
    // 1_700_000_000 seconds is 2023-11-14T22:13:20Z.
    let cutoff = 1_700_000_000_000_i64;
    for start_date in [json!(""), Value::Null] {
        let window = (
            json!({"start_date": start_date, "cutoff_utc_ms": cutoff}),
            BTreeMap::new(),
        );
        assert_eq!(window_key_of(&window), "2023-11-14");
    }
    let window = (json!({"cutoff_utc_ms": cutoff}), BTreeMap::new());
    assert_eq!(window_key_of(&window), "2023-11-14");
    let window = (
        json!({"start_date": "1970-01-01", "cutoff_utc_ms": cutoff}),
        BTreeMap::new(),
    );
    assert_eq!(window_key_of(&window), "1970-01-01");

    let draft: Request = serde_json::from_value(json!({
        "scope": {"level":"ap", "id":"12"}, "apply_method": "live",
        "standard": {"channel": 11},
    }))
    .unwrap();
    let revision = Revision {
        draft: [0; 32],
        plan: [0; 32],
        cutoff,
    };
    let stored = ApprovalEnvelope {
        v: APPROVAL_VERSION,
        draft,
        approved_revision: revision.clone(),
        window_key: "1970-01-01".into(),
    };
    assert_eq!(stored_window_key(&stored), "1970-01-01");

    // Legacy envelopes without window_key fall back to the cutoff UTC date.
    let legacy = serde_json::to_value(&stored).unwrap();
    let legacy = legacy.as_object().unwrap().clone();
    let mut legacy: serde_json::Map<String, Value> = legacy;
    legacy.remove("window_key");
    let decoded: ApprovalEnvelope = serde_json::from_value(Value::Object(legacy)).unwrap();
    assert_eq!(decoded.window_key, "");
    assert_eq!(stored_window_key(&decoded), "2023-11-14");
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
        window_key: "1970-01-01".into(),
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
#[allow(clippy::too_many_lines)]
async fn approval_proof_stores_versioned_revision_and_one_audit_row() {
    let (_dir, store) = open_store().await;
    let admin = Admin::for_test();
    let now = Timestamp::now();
    seed_applicable_target(&store, &admin, now).await;
    sqlx::query(
        "INSERT INTO standard_assignments (scope_level, scope_id, field, value_json, actor)
         VALUES ('ap', '1', 'channel', '6', 'fixture')",
    )
    .execute(&store.database)
    .await
    .unwrap();
    let service = admission::Service::open(&store.database).await.unwrap();
    let state = Service::new(store.clone()).unwrap();
    let draft_json = json!({
        "scope": {"level": "site", "id": "1"}, "apply_method": "live", "standard": {"channel": 11},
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
    assert_eq!(submit(proof.clone()).await.unwrap().1.0, response);
    let plan_digest = response["plan_digest"].as_str().unwrap();
    assert_eq!(plan_digest.len(), 64);
    assert!(
        plan_digest
            .bytes()
            .all(|byte| byte.is_ascii_hexdigit() && !byte.is_ascii_uppercase())
    );
    assert_eq!(plan_digest, hex_digest(&digest(&draft_json)));
    let stored_digest: Vec<u8> =
        sqlx::query_scalar("SELECT intent_digest FROM config_job_admission WHERE job_id = ?")
            .bind(id)
            .fetch_one(&store.database)
            .await
            .unwrap();
    let stored: [u8; 32] = stored_digest.as_slice().try_into().unwrap();
    assert_eq!(plan_digest, hex_digest(&stored));
    assert_eq!(
        response["window_key"].as_str().unwrap(),
        window.0["start_date"].as_str().unwrap()
    );
    let fresh_window_key = response["window_key"].as_str().unwrap();
    assert_ne!(fresh_window_key, "");
    assert_eq!(fresh_window_key.len(), 10);
    assert_eq!(&fresh_window_key[4..5], "-");
    assert_eq!(&fresh_window_key[7..8], "-");
    assert!(
        fresh_window_key
            .bytes()
            .all(|byte| byte.is_ascii_digit() || byte == b'-')
    );
    // Idempotent replay returns the exact original response.
    let (replay_status, Json(replay)) = submit(proof.clone()).await.unwrap();
    assert_eq!(replay_status, StatusCode::ACCEPTED);
    assert_eq!(replay, response);
    assert_eq!(replay["window_key"].as_str().unwrap(), fresh_window_key);
    assert_eq!(replay["plan_digest"].as_str().unwrap(), plan_digest);
    assert_eq!(replay["plan_digest"].as_str().unwrap().len(), 64);

    let (intent, targets): (String, String) =
        sqlx::query_as("SELECT intent_json, target_ids FROM config_job_admission WHERE job_id = ?")
            .bind(id)
            .fetch_one(&store.database)
            .await
            .unwrap();
    let patch = effective_patch(&mut store.database.acquire().await.unwrap(), &intent, 1)
        .await
        .unwrap();
    assert_eq!(patch, json!({"channel": 6}));
    assert_eq!(plan.targets[0].patch_digest, digest(&patch));
    let envelope = ApprovalEnvelope::decode(&intent).unwrap();
    assert_eq!(envelope.v, APPROVAL_VERSION);
    assert_eq!(serde_json::to_value(envelope.draft).unwrap(), draft_json);
    assert_eq!(envelope.approved_revision.draft, expected.draft);
    assert_eq!(envelope.approved_revision.plan, expected.plan);
    assert_eq!(envelope.approved_revision.cutoff, expected.cutoff);
    assert_eq!(envelope.window_key, fresh_window_key);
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
    let approved_revision = revision(&draft, &plan, &window, epoch).unwrap();
    let envelope = ApprovalEnvelope {
        v: APPROVAL_VERSION,
        approved_revision,
        draft,
        window_key: window_key_of(&window),
    };
    sqlx::query("UPDATE config_job_admission SET intent_json = ? WHERE job_id = ?")
        .bind(serde_json::to_string(&envelope).unwrap())
        .bind(job)
        .execute(&mut *tx)
        .await
        .unwrap();
    tx.commit().await.unwrap();
}

#[test]
fn permit_binds_every_target_field_and_value() {
    let changes = json!({
        "ntp":"time.example", "syslog":"log.example",
        "timezone":"Europe/Paris", "dns":["192.0.2.1","192.0.2.2"]
    });
    let window = (
        json!({"start_date":"1970-01-01","cutoff_utc_ms":1000}),
        BTreeMap::new(),
    );
    let fixture = |patch: &Value| {
        let draft: Request = serde_json::from_value(json!({
            "scope":{"level":"ap","id":"1"}, "apply_method":"read-modify-write", "standard":patch,
        }))
        .unwrap();
        let plan = Plan {
            targets: vec![Target {
                device_id: 1,
                vendor: "fixture".into(),
                model: "ap".into(),
                firmware: Some("1".into()),
                apply_method: draft.apply_method.clone(),
                class: ChangeClass::Safe,
                held: false,
                scopes: [None, None, None, None, None, Some("1".into()), None],
                revisions: vec![],
                patch_digest: digest(patch),
            }],
            gaps: vec![],
            impact: Impact::default(),
            firmware_fresh_until_ms: Some(1000),
        };
        let approved = ApprovalEnvelope {
            v: APPROVAL_VERSION,
            approved_revision: revision(&draft, &plan, &window, 0).unwrap(),
            draft,
            window_key: window_key_of(&window),
        };
        (approved, plan)
    };
    let (approved, plan) = fixture(&changes);
    let now = Timestamp::UNIX_EPOCH;
    let check = |id, capture| approved.check_permit(&plan, &window, 0, now, id, capture);
    let capture = |patch: &Value| Some(("1", digest(patch)));
    assert!(check(1, None).is_err());
    assert!(check(2, capture(&changes)).is_err());
    assert!(check(1, Some(("2", digest(&changes)))).is_err());
    assert_eq!(check(1, capture(&changes)).unwrap(), 1000);
    for (field, other) in [
        ("ntp", json!("other.example")),
        ("syslog", json!("other.example")),
        ("timezone", json!("Europe/London")),
        ("dns", json!(["192.0.2.1", "192.0.2.3"])),
    ] {
        let mut tampered = changes.clone();
        tampered[field] = other;
        assert!(check(1, capture(&tampered)).is_err(), "{field}");
        tampered.as_object_mut().unwrap().remove(field);
        assert!(check(1, capture(&tampered)).is_err(), "{field}");
        let single = json!({field:changes[field]});
        let (approved, plan) = fixture(&single);
        let check_single = |patch| approved.check_permit(&plan, &window, 0, now, 1, capture(patch));
        assert!(check_single(&single).is_ok());
        assert!(check_single(&changes).is_err());
    }
}
