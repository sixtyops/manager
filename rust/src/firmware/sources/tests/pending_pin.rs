use super::pending::{CHECKSUM_CHANGED, Intent, METADATA_MISSING, load, matching, settle};
use super::*;

const BETA: &str = "1.15.2.55273";
const RELEASES: &str = "/api/firmware/releases";

fn beta_sha() -> String {
    hex_digest(Sha256::new_with_prefix(b"beta"))
}

/// Keep beta 1.15.2 as a discovered release with no stored image.
async fn discovered(store: &Store) -> axum::Router {
    seed(store).await;
    schedule(store).await;
    let sha = beta_sha();
    sqlx::query("UPDATE firmware_releases SET sha256=NULL WHERE sha256=?")
        .bind(&sha)
        .execute(&store.database)
        .await
        .unwrap();
    sqlx::query("DELETE FROM firmware_artifacts WHERE sha256=?")
        .bind(&sha)
        .execute(&store.database)
        .await
        .unwrap();
    std::fs::remove_file(store.directory.join(&sha)).unwrap();
    router(store.clone()).layer(Extension(Admin::for_test()))
}

fn pin(version: &Value) -> Value {
    json!({"vendor":"tachyon","family":"tna-30x","version":version})
}

async fn target(app: &axum::Router) -> Value {
    call(app.clone(), "GET", RELEASES, None).await.1["families"][0]["target"].clone()
}

async fn download(store: &Store, intent: &Intent, bytes: &'static str) -> Result<(), Error> {
    let release = matching(intent, seed_rows())?;
    let name = binary_name(Feed::TACHYON_FEED.0, &release.url)?;
    release
        .install(store, None, name, response(bytes), None)
        .await
}

async fn audits(store: &Store, action: &str) -> i64 {
    sqlx::query_scalar("SELECT count(*) FROM audit_events WHERE action=?")
        .bind(action)
        .fetch_one(&store.database)
        .await
        .unwrap()
}

#[tokio::test]
async fn pending_pin_blocks_admission_until_the_digest_is_verified() {
    let dir = tempfile::tempdir().unwrap();
    let store = open(dir.path()).await;
    let app = discovered(&store).await;
    let mut security = pin(&json!(BETA));
    security["security_override"] = json!(true);
    let (status, body) = call(app.clone(), "POST", TARGETS, Some(security)).await;
    assert_eq!(status, StatusCode::CONFLICT, "{body}");

    let (status, family) = call(app.clone(), "POST", TARGETS, Some(pin(&json!(BETA)))).await;
    assert_eq!(status, StatusCode::OK, "{family}");
    let pending = &family["target"];
    assert_eq!(pending["version"], BETA);
    assert_eq!(pending["pinned"], true);
    assert!(pending["sha256"].is_null());
    assert_eq!(pending["verification_state"], "downloading");
    assert_eq!(family["latest_stable"]["version"], "1.15.1.55177");

    // A repeat pin and a cadence change keep the active download.
    let generation = || async {
        sqlx::query_scalar::<_, i64>("SELECT pending_generation FROM firmware_family_targets")
            .fetch_one(&store.database)
            .await
            .unwrap()
    };
    let first = generation().await;
    call(app.clone(), "POST", TARGETS, Some(pin(&json!(BETA)))).await;
    let cadence = json!({"vendor":"tachyon","family":"tna-30x","min_days_between_updates":30});
    let (_, family) = call(app.clone(), "POST", TARGETS, Some(cadence)).await;
    assert_eq!(family["target"]["verification_state"], "downloading");
    assert_eq!(generation().await, first);
    let keep = json!({"vendor":"tachyon","family":"tna-30x","security_override":true});
    assert_eq!(
        call(app.clone(), "POST", TARGETS, Some(keep)).await.0,
        StatusCode::CONFLICT
    );

    // Admission refuses the unverified target. It never falls back to stable.
    let (_, preview) = call(app.clone(), "GET", PREVIEW, None).await;
    assert_eq!(preview["curve"]["planned"], 0);
    assert!(preview["groups"].as_array().unwrap().iter().all(|group| {
        group["target_version"].is_null()
            && group["blocked_reason"] == "The pinned image is downloading. Wait for verification."
    }));
    assert_eq!(
        call(app.clone(), "POST", AUTO, Some(json!({}))).await.1["detail"],
        "No eligible radios."
    );

    // The durable intent survives a restart.
    store.database.close().await;
    drop(store);
    let store = open(dir.path()).await;
    let app = router(store.clone()).layer(Extension(Admin::for_test()));
    let intents = load(&store).await.unwrap();
    assert_eq!(intents.len(), 1);
    let intent = &intents[0];
    assert_eq!(
        (intent.version.as_str(), intent.checksum.clone()),
        (BETA, beta_sha())
    );

    download(&store, intent, "beta").await.unwrap();
    assert_eq!(target(&app).await["verification_state"], "downloading");
    settle(&store, None, intent, Ok(())).await.unwrap();
    let verified = target(&app).await;
    assert_eq!(verified["sha256"], beta_sha());
    assert_eq!(verified["verification_state"], "verified");
    assert_eq!(verified["version"], BETA);
    assert_eq!(audits(&store, "firmware.target.verified").await, 1);

    let (status, created) = call(app, "POST", AUTO, Some(json!({}))).await;
    assert_eq!(status, StatusCode::CREATED, "{created}");
    let versions: Vec<(String, String)> = sqlx::query_as(
        "SELECT DISTINCT target_version,artifact_sha256 FROM firmware_rollout_devices",
    )
    .fetch_all(&store.database)
    .await
    .unwrap();
    assert_eq!(versions, vec![(BETA.to_owned(), beta_sha())]);
    let rollout = crate::firmware::rollout::load(&store.database, created["id"].as_i64().unwrap())
        .await
        .unwrap();
    assert!(crate::firmware::rollout::web::plan_artifacts_ready(&store, &rollout).await);
}

#[tokio::test]
async fn failed_download_alerts_and_retry_requeues_the_same_version() {
    let dir = tempfile::tempdir().unwrap();
    let store = open(dir.path()).await;
    let app = discovered(&store).await;
    call(app.clone(), "POST", TARGETS, Some(pin(&json!(BETA)))).await;
    let intent = load(&store).await.unwrap().remove(0);

    let error = download(&store, &intent, "truncated").await.unwrap_err();
    settle(&store, None, &intent, Err(error)).await.unwrap();
    let failed = target(&app).await;
    assert_eq!(failed["version"], BETA);
    assert_eq!(failed["verification_state"], "verify_failed");
    assert_eq!(
        failed["verification_error"],
        "The vendor release or download failed verification."
    );
    assert_eq!(audits(&store, "firmware.sync_failed").await, 1);
    let alert: (String, String) = sqlx::query_as(
        "SELECT target,json_extract(detail_json,'$.version') FROM audit_events
         WHERE action='firmware.sync_failed'",
    )
    .fetch_one(&store.database)
    .await
    .unwrap();
    assert_eq!(
        alert,
        ("firmware.target.tachyon.tna-30x".into(), BETA.into())
    );
    // One release failure does not claim or clear whole-catalog freshness.
    let freshness: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM settings WHERE key IN ('firmware.last_checked_at',
         'firmware.sync_failure_started_at','firmware.sync_stale_alerted_at')",
    )
    .fetch_one(&store.database)
    .await
    .unwrap();
    assert_eq!(freshness, 0);
    let (_, preview) = call(app.clone(), "GET", PREVIEW, None).await;
    assert_eq!(preview["curve"]["planned"], 0);
    assert_eq!(
        preview["groups"][0]["blocked_reason"],
        "The pinned image failed verification. Retry the download."
    );
    // A second completion of the same attempt does not alert again.
    settle(&store, None, &intent, Err(Error::Vendor))
        .await
        .unwrap();
    assert_eq!(audits(&store, "firmware.sync_failed").await, 1);
    assert!(load(&store).await.unwrap().is_empty());

    let (_, retried) = call(app.clone(), "POST", TARGETS, Some(pin(&json!(BETA)))).await;
    assert_eq!(retried["target"]["verification_state"], "downloading");
    assert!(retried["target"]["verification_error"].is_null());
    let retry = load(&store).await.unwrap().remove(0);
    assert!(retry.generation > intent.generation);

    // A stale completion cannot bind the digest for the new attempt.
    download(&store, &retry, "beta").await.unwrap();
    settle(&store, None, &intent, Ok(())).await.unwrap();
    assert_eq!(target(&app).await["verification_state"], "downloading");
    settle(&store, None, &retry, Ok(())).await.unwrap();
    assert_eq!(target(&app).await["sha256"], beta_sha());
}

#[tokio::test]
async fn follow_or_repin_while_fetching_discards_the_download() {
    let dir = tempfile::tempdir().unwrap();
    let store = open(dir.path()).await;
    let app = discovered(&store).await;
    call(app.clone(), "POST", TARGETS, Some(pin(&json!(BETA)))).await;
    let intent = load(&store).await.unwrap().remove(0);
    let (_, followed) = call(app.clone(), "POST", TARGETS, Some(pin(&Value::Null))).await;
    assert_eq!(followed["target"]["pinned"], false);
    download(&store, &intent, "beta").await.unwrap();
    settle(&store, None, &intent, Ok(())).await.unwrap();
    let current = target(&app).await;
    assert_eq!(current["pinned"], false);
    assert_eq!(current["version"], "1.15.1.55177");
    assert_eq!(audits(&store, "firmware.target.verified").await, 0);

    // The image is now cached. A new pin binds it at once, as before.
    let (_, cached) = call(app, "POST", TARGETS, Some(pin(&json!(BETA)))).await;
    assert_eq!(cached["target"]["sha256"], beta_sha());
    assert_eq!(cached["target"]["verification_state"], "verified");
    assert!(load(&store).await.unwrap().is_empty());
}

#[tokio::test]
async fn corrupt_blob_or_changed_metadata_fail_closed() {
    let dir = tempfile::tempdir().unwrap();
    let store = open(dir.path()).await;
    let app = discovered(&store).await;
    call(app.clone(), "POST", TARGETS, Some(pin(&json!(BETA)))).await;
    let intent = load(&store).await.unwrap().remove(0);
    download(&store, &intent, "beta").await.unwrap();
    std::fs::write(store.directory.join(beta_sha()), b"bad!").unwrap();
    settle(&store, None, &intent, Ok(())).await.unwrap();
    let failed = target(&app).await;
    assert_eq!(failed["verification_state"], "verify_failed");
    assert_eq!(
        failed["verification_error"],
        "The downloaded image is missing or corrupt."
    );

    let mut rows = seed_rows();
    assert!(matches!(
        matching(&intent, Vec::new()),
        Err(Error::Conflict(METADATA_MISSING))
    ));
    rows[1].checksum = "0".repeat(64);
    assert!(matches!(
        matching(&intent, rows),
        Err(Error::Conflict(CHECKSUM_CHANGED))
    ));
}

#[test]
fn only_cambium_may_omit_the_vendor_checksum() {
    let release = |vendor: &str, checksum: &str| Release {
        vendor: vendor.into(),
        family: "f".into(),
        version: "1".into(),
        url: String::new(),
        channel: "stable",
        checksum: checksum.into(),
        auto_download: false,
    };
    let intent = |vendor: &str, checksum: &str| Intent {
        vendor: vendor.into(),
        family: "f".into(),
        version: "1".into(),
        checksum: checksum.into(),
        generation: 1,
    };
    let local = "a".repeat(64);
    assert!(matching(&intent("cambium", ""), vec![release("cambium", "")]).is_ok());
    // A cached first download stores its local SHA-256. `Release::record` rejects a change.
    assert!(matching(&intent("cambium", &local), vec![release("cambium", "")]).is_ok());
    assert!(matching(&intent("tachyon", &local), vec![release("tachyon", "")]).is_err());
    assert!(matching(&intent("tachyon", ""), vec![release("tachyon", &local)]).is_err());
}
