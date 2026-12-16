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
async fn cancelling_a_failed_rollout_opens_the_next_window_only() {
    let dir = tempfile::tempdir().unwrap();
    let store = open(dir.path()).await;
    seed(&store).await;
    schedule(&store).await;
    let app = router(store.clone()).layer(Extension(Admin::for_test()));
    let (status, rollout) = call(app.clone(), "POST", AUTO, Some(json!({}))).await;
    assert_eq!(status, StatusCode::CREATED, "{rollout}");
    let id = rollout["id"].as_i64().unwrap();
    let window = rollout["window_key"].as_str().unwrap();
    sqlx::query("UPDATE firmware_rollouts SET status='held',held_reason='failed',window_key='prior' WHERE id=?")
        .bind(id).execute(&store.database).await.unwrap();
    sqlx::query(
        "UPDATE firmware_rollout_devices SET status='failed' WHERE rollout_id=? AND position=0",
    )
    .bind(id)
    .execute(&store.database)
    .await
    .unwrap();

    let (status, blocked) = call(app.clone(), "POST", AUTO, Some(json!({}))).await;
    assert_eq!(status, StatusCode::CONFLICT);
    let (_, preview) = call(app.clone(), "GET", PREVIEW, None).await;
    assert_eq!(preview["groups"][0]["blocked_reason"], blocked["detail"]);
    sqlx::query("UPDATE firmware_rollouts SET window_key=? WHERE id=?")
        .bind(window)
        .bind(id)
        .execute(&store.database)
        .await
        .unwrap();
    let cancel = format!("/api/firmware/rollouts/{id}/cancel");
    let (status, cancelled) = call(app.clone(), "POST", &cancel, None).await;
    assert_eq!(status, StatusCode::OK, "{cancelled}");
    assert_eq!(cancelled["status"], "cancelled");
    assert_eq!(cancelled["members"][0]["status"], "failed");
    let (status, same_window) = call(app.clone(), "POST", AUTO, Some(json!({}))).await;
    assert_eq!(status, StatusCode::CONFLICT);
    assert_eq!(same_window["detail"], blocked["detail"]);

    let (_, preview) = call(app.clone(), "GET", PREVIEW, None).await;
    assert_eq!(preview["window"]["window_key"], window);
    assert_eq!(preview["groups"][0]["blocked_reason"], blocked["detail"]);

    sqlx::query(
        "UPDATE firmware_rollouts SET window_key='prior',
         start_utc_ms=start_utc_ms-86400000, cutoff_utc_ms=cutoff_utc_ms-86400000 WHERE id=?",
    )
    .bind(id)
    .execute(&store.database)
    .await
    .unwrap();
    let (status, next) = call(app.clone(), "POST", AUTO, Some(json!({}))).await;
    assert_eq!(status, StatusCode::CREATED, "{next}");
    assert_eq!(next["status"], "queued");
    assert_eq!(
        next["members"][0]["device_id"],
        cancelled["members"][0]["device_id"]
    );
    assert_ne!(next["id"], rollout["id"]);

    sqlx::raw_sql(
        "INSERT INTO users(id,username,password_hash,role) VALUES (1,'operator','','admin');
         INSERT INTO hardware_keys(id,user_id,credential_id,public_key_sec1,label)
           VALUES (1,1,x'01',x'02','key');",
    )
    .execute(&store.database)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO armed_grants(plan_digest,window_key,key_id,user_id,sign_count,armed_at,expires_at)
         VALUES (?,?,1,1,1,unixepoch(),unixepoch()+600)",
    )
    .bind(next["plan_digest"].as_str().unwrap())
    .bind(window)
    .execute(&store.database)
    .await
    .unwrap();
    let (_, preview) = call(app, "GET", PREVIEW, None).await;
    assert_eq!(preview["rollout"]["id"], next["id"]);
    assert_eq!(preview["rollout"]["armed"], true);
}
