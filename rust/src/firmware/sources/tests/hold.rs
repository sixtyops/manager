use super::*;

#[tokio::test]
async fn auto_hold_blocks_preview_candidates_approvals_and_rollout() {
    let dir = tempfile::tempdir().unwrap();
    let store = open(dir.path()).await;
    seed(&store).await;
    schedule(&store).await;
    let sha = hex_digest(Sha256::new_with_prefix(b"abc"));
    sqlx::query("UPDATE firmware_artifacts SET filename='tna-30x-v1.15.1-r55177-29990101-image.bin' WHERE sha256=?")
        .bind(sha)
        .execute(&store.database)
        .await
        .unwrap();
    let app = router(store.clone()).layer(Extension(Admin::for_test()));

    let (_, preview) = call(app.clone(), "GET", PREVIEW, None).await;
    let blocked = preview["groups"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|group| group["blocked_reason"] == "Firmware Hold is active for this family.")
        .collect::<Vec<_>>();
    assert_eq!(blocked.len(), 2);
    assert!(blocked.iter().all(|group| group["canary"] == false));
    assert_eq!(
        call(app.clone(), "POST", AUTO, Some(json!({}))).await.1["detail"],
        "No eligible radios."
    );
    let counts: (i64, i64) = sqlx::query_as(
        "SELECT (SELECT count(*) FROM firmware_approvals),
                (SELECT count(*) FROM firmware_rollouts)",
    )
    .fetch_one(&store.database)
    .await
    .unwrap();
    assert_eq!(counts, (0, 0));
}

#[tokio::test]
async fn early_clearance_requires_current_verified_success_on_the_target() {
    let dir = tempfile::tempdir().unwrap();
    let store = open(dir.path()).await;
    seed(&store).await;
    schedule(&store).await;
    let app = router(store.clone()).layer(Extension(Admin::for_test()));
    sqlx::raw_sql(
        "UPDATE firmware_artifacts SET filename=replace(filename,'20000101','29990101');
        UPDATE devices SET firmware_version='1.15.1.55177' WHERE id=1;",
    )
    .execute(&store.database)
    .await
    .unwrap();
    let preview = || call(app.clone(), "GET", PREVIEW, None);
    assert_eq!(preview().await.1["groups"][0]["canary"], false);
    let attempt = "INSERT INTO firmware_attempts(device_id,artifact_sha256,model,starting_version,target_version,state,outcome)
        SELECT 1,sha256,'TNA-301','1.12.3.55002',version,?,? FROM firmware_releases WHERE channel='stable'";
    sqlx::query(attempt)
        .bind("succeeded")
        .bind("verified")
        .execute(&store.database)
        .await
        .unwrap();
    assert_eq!(preview().await.1["groups"][0]["canary"], false);
    for (status, age, error, allowed) in [
        ("offline", 0, None, false),
        ("online", 180, None, false),
        ("online", -3600, None, false),
        ("online", 0, Some("poll failed"), false),
        ("online", 0, None, true),
    ] {
        sqlx::query(
            "UPDATE devices SET measured_status=?, observed_at=unixepoch()-?,
             last_seen_at=unixepoch()-?, last_error=? WHERE id=1",
        )
        .bind(status)
        .bind(age)
        .bind(age)
        .bind(error)
        .execute(&store.database)
        .await
        .unwrap();
        assert_eq!(preview().await.1["groups"][0]["canary"], allowed);
    }
    sqlx::query("INSERT INTO settings VALUES('firmware_canary_hold_days','0')")
        .execute(&store.database)
        .await
        .unwrap();
    assert_eq!(preview().await.1["groups"][0]["canary"], false);
    sqlx::query("DELETE FROM settings WHERE key='firmware_canary_hold_days'")
        .execute(&store.database)
        .await
        .unwrap();
    sqlx::query(attempt)
        .bind("failed")
        .bind("failed")
        .execute(&store.database)
        .await
        .unwrap();
    assert_eq!(preview().await.1["groups"][0]["canary"], false);
}

#[tokio::test]
async fn cancelled_same_window_failure_blocks_auto_recreation() {
    let dir = tempfile::tempdir().unwrap();
    let store = open(dir.path()).await;
    seed(&store).await;
    schedule(&store).await;
    let app = router(store.clone()).layer(Extension(Admin::for_test()));
    let (status, rollout) = call(app.clone(), "POST", AUTO, Some(json!({}))).await;
    assert_eq!(status, StatusCode::CREATED, "{rollout}");
    let id = rollout["id"].as_i64().unwrap();
    sqlx::query("UPDATE firmware_rollouts SET status='cancelled',held_reason='failed' WHERE id=?")
        .bind(id)
        .execute(&store.database)
        .await
        .unwrap();
    sqlx::query(
        "UPDATE firmware_rollout_devices SET status='failed' WHERE rollout_id=? AND position=0",
    )
    .bind(id)
    .execute(&store.database)
    .await
    .unwrap();

    let (status, body) = call(app.clone(), "POST", AUTO, Some(json!({}))).await;
    assert_eq!(status, StatusCode::CONFLICT);
    assert_eq!(
        body["detail"],
        "A prior scheduled firmware failure needs resolution."
    );
    let count: i64 = sqlx::query_scalar("SELECT count(*) FROM firmware_rollouts")
        .fetch_one(&store.database)
        .await
        .unwrap();
    assert_eq!(count, 1);
    sqlx::query("UPDATE firmware_rollouts SET window_key='prior', status='held'")
        .execute(&store.database)
        .await
        .unwrap();
    let (_, preview) = call(app.clone(), "GET", PREVIEW, None).await;
    assert_eq!(preview["groups"][0]["canary"], false);
    assert_eq!(preview["groups"][0]["blocked_reason"], body["detail"]);
    assert_eq!(
        call(app.clone(), "POST", AUTO, Some(json!({}))).await.0,
        StatusCode::CONFLICT
    );
    sqlx::query(
        "UPDATE firmware_rollouts SET status='cancelled', updated_at='2000-01-01T00:00:00.000Z'",
    )
    .execute(&store.database)
    .await
    .unwrap();
    assert_eq!(
        call(app.clone(), "POST", AUTO, Some(json!({}))).await.0,
        StatusCode::CONFLICT
    );
    let proof = "INSERT INTO firmware_attempts(device_id,artifact_sha256,model,starting_version,target_version,state,outcome)
         SELECT device_id,artifact_sha256,model,starting_version,target_version,?,?
         FROM firmware_rollout_devices WHERE rollout_id=? AND status='failed'";
    for (state, outcome) in [("succeeded", "verified"), ("failed", "failed")] {
        sqlx::query(proof)
            .bind(state)
            .bind(outcome)
            .bind(id)
            .execute(&store.database)
            .await
            .unwrap();
    }
    assert_eq!(
        call(app.clone(), "POST", AUTO, Some(json!({}))).await.0,
        StatusCode::CONFLICT
    );
    sqlx::query(proof)
        .bind("succeeded")
        .bind("verified")
        .bind(id)
        .execute(&store.database)
        .await
        .unwrap();
    sqlx::query("UPDATE devices SET firmware_version='1.15.1.55177' WHERE id=2")
        .execute(&store.database)
        .await
        .unwrap();
    assert_eq!(
        call(app, "POST", AUTO, Some(json!({}))).await.0,
        StatusCode::CREATED
    );
}
