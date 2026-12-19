use super::*;
use crate::{
    bootstrap::storage::Database,
    firmware::{downgrade_tests::call, router},
    recovery::SecretStore,
};
use axum::http::StatusCode;

mod hold;
mod pending_pin;
mod restore;

const TNA: &str =
    include_str!("../../../../tests/fixtures/tachyon_firmware/tna_300_beta_label.html");
const PREVIEW: &str = "/api/firmware/plan-preview";
const AUTO: &str = "/api/firmware/rollouts/auto";
const TARGETS: &str = "/api/firmware/targets";

#[test]
fn vendor_rows_bind_channel_family_build_and_checksum() {
    let source = Feed::TACHYON_FEED.0;
    let rows = source.parse(&source.families()[0], TNA).unwrap();
    assert_eq!(rows.len(), 2);
    assert_eq!(rows[0].version, "1.15.1.55177");
    assert_eq!(rows[0].channel, "stable");
    assert_eq!(rows[1].channel, "beta");
    assert_eq!(rows[1].checksum, "827ea7aebb538e34bd05642b034c82eb");
    let other = source
        .parse(
            &source.families()[1],
            include_str!("../../../../tests/fixtures/tachyon_firmware/tna_303l_live.html"),
        )
        .unwrap();
    assert_eq!(other.len(), 1);
    assert_eq!(other[0].version, "1.15.1.8541");
    let switch = source
        .parse(
            &source.families()[2],
            include_str!("../../../../tests/fixtures/tachyon_firmware/tns_100.html"),
        )
        .unwrap();
    assert_eq!(switch[0].checksum, "3".repeat(32));
}

#[test]
fn tna_305_family_parses_live_page_and_maps_models() {
    let source = Feed::TACHYON_FEED.0;
    let family = &source.families()[3];
    assert_eq!(family.family, "tna-305");
    assert_eq!(family.article(), "67000753063-tna-305-firmware-releases");
    assert!(family.matches_model("TNA-305A") && family.matches_model("TNA-305X"));
    assert!(source.families()[1].matches_model("TNA-303L-65-LIB"));
    let rows = source
        .parse(
            family,
            include_str!("../../../../tests/fixtures/tachyon_firmware/tna_305_live.html"),
        )
        .unwrap();
    assert_eq!(rows.len(), 2);
    assert_eq!(
        (rows[0].channel, rows[0].version.as_str()),
        ("stable", "1.15.0.8638")
    );
    assert_eq!(
        (rows[1].channel, rows[1].version.as_str()),
        ("beta", "1.15.1.8706")
    );
    assert_eq!(rows[0].family, "tna-305");
}

#[test]
fn reject_ambiguous_missing_or_foreign_images() {
    let source = Feed::TACHYON_FEED.0;
    for page in [
        TNA.repeat(2),
        TNA.replace("c96334184446ac1289d24d97494a9dff", ""),
        TNA.replace("tna-30x-", "tna-303l-"),
        TNA.replace("Latest stable", "Latest stable beta"),
        TNA.replace("v1.15.1</a>", "v1.15.2</a>"),
    ] {
        assert!(source.parse(&source.families()[0], &page).is_err());
    }
    for url in [
        "http://tachyon-networks.com/fw/test.bin",
        "https://tachyon-networks.com.evil/fw/test.bin",
        "https://tachyon-networks.com/fw/../test.bin",
        "https://tachyon-networks.com/fw/a%2fb.bin",
        "https://tachyon-networks.com/fw/x?file=.bin",
        "https://127.0.0.1/fw/test.bin",
    ] {
        assert!(binary_name(source, url).is_err());
    }
}

pub(super) async fn open(root: &std::path::Path) -> Store {
    open_with_feeds(root, crate::bootstrap::firmware_feeds()).await
}

async fn open_with_feeds(root: &std::path::Path, feeds: Feeds) -> Store {
    let path = root.join("data/manager.db");
    let database = Database::open(&path).await.unwrap();
    let recovery = SecretStore::open(
        database.pool().clone(),
        root.join("keys"),
        root.join("backups"),
    )
    .await
    .unwrap();
    Store::open_with_feeds(recovery, &path, feeds)
        .await
        .unwrap()
}

#[test]
fn bootstrap_registers_all_feed_families_in_order() {
    let feeds = crate::bootstrap::firmware_feeds();
    assert_eq!(feeds.sources().count(), 3);
    let expected = tachyon::Tachyon
        .families()
        .iter()
        .chain(wave::Wave.families())
        .chain(cambium::Cambium.families());
    assert!(feeds.registered().eq(expected));
}

#[tokio::test]
async fn empty_feeds_disable_refresh_without_clearing_stale_state() {
    let dir = tempfile::tempdir().unwrap();
    let store = open_with_feeds(dir.path(), Feeds::new(&[])).await;
    sqlx::query("INSERT INTO settings VALUES ('firmware.sync_stale_alerted_at','11'),('firmware.sync_failure_started_at','10')")
        .execute(&store.database).await.unwrap();
    let app = router(store.clone()).layer(Extension(Admin::for_test()));
    let (status, body) = call(app.clone(), "GET", "/api/firmware/releases", None).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["families"], json!([]));
    assert_eq!(
        call(app, "POST", "/api/firmware/fetch", Some(json!({})))
            .await
            .0,
        StatusCode::CONFLICT
    );
    let (_stop, receiver) = watch::channel(false);
    tokio::time::timeout(
        Duration::from_secs(1),
        store.sync_releases(Arc::new(RwLock::new(())), receiver),
    )
    .await
    .unwrap();
    let values: Vec<String> = sqlx::query_scalar("SELECT value FROM settings WHERE key IN ('firmware.last_checked_at','firmware.sync_stale_alerted_at','firmware.sync_failure_started_at') ORDER BY key")
        .fetch_all(&store.database).await.unwrap();
    assert_eq!(values, ["10", "11"]);
}

#[tokio::test]
async fn empty_feeds_preserve_upload_and_verified_pin_after_restart() {
    let dir = tempfile::tempdir().unwrap();
    let store = open(dir.path()).await;
    seed(&store).await;
    let app = router(store.clone()).layer(Extension(Admin::for_test()));
    let pin = json!({"vendor":"tachyon","family":"tna-30x","version":"1.15.2.55273"});
    let (status, pinned) = call(app, "POST", TARGETS, Some(pin)).await;
    assert_eq!(status, StatusCode::OK, "{pinned}");
    assert_eq!(pinned["target"]["pinned"], true);
    store.database.close().await;
    let store = open_with_feeds(dir.path(), Feeds::new(&[])).await;
    let (mut file, path) = staging(&store.directory).await.unwrap();
    file.write_all(b"local").await.unwrap();
    file.flush().await.unwrap();
    let digest = hex_digest(Sha256::new_with_prefix(b"local"));
    let actor = crate::auth::InventoryActor::for_test();
    publish(
        &store,
        Publication::Upload(&actor),
        path,
        "local.bin",
        &digest,
        5,
    )
    .await
    .unwrap();
    store.database.close().await;
    let store = open_with_feeds(dir.path(), Feeds::new(&[])).await;
    assert!(
        crate::firmware::check_blob(&store, &digest, 5)
            .await
            .unwrap()
    );
    let app = router(store.clone()).layer(Extension(Admin::for_test()));
    let (status, body) = call(app, "GET", "/api/firmware/releases", None).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["families"][0]["target"], pinned["target"]);
    let app = crate::firmware::upload_router(store).layer(Extension(actor));
    let (status, body) = call(app, "GET", "/api/firmware/artifacts", None).await;
    assert_eq!(status, StatusCode::OK);
    assert!(
        body["artifacts"]
            .as_array()
            .unwrap()
            .iter()
            .any(|a| a["sha256"] == digest)
    );
}

fn response(bytes: &'static str) -> reqwest::Response {
    axum::http::Response::new(bytes).into()
}

/// Stable 1.15.1 (image `abc`) and beta 1.15.2 (image `beta`) as the vendor lists them.
fn seed_rows() -> Vec<Release> {
    let source = Feed::TACHYON_FEED.0;
    let fixture = TNA
        .replace("20260728", "20000101")
        .replace("20261202", "20000102");
    let mut rows = source.parse(&source.families()[0], &fixture).unwrap();
    rows[0].checksum = "900150983cd24fb0d6963f7d28e17f72".into();
    rows[1].checksum = hex_digest(Sha256::new_with_prefix(b"beta"));
    rows
}

async fn seed(store: &Store) {
    let source = Feed::TACHYON_FEED.0;
    let rows = seed_rows();
    for (row, bytes) in rows.iter().zip(["abc", "beta"]) {
        row.discover(store).await.unwrap();
        let name = binary_name(source, &row.url).unwrap();
        assert!(
            row.install(store, None, name, response("bad"), None)
                .await
                .is_err()
        );
        row.install(store, None, name, response(bytes), None)
            .await
            .unwrap();
        assert!(
            !row.download(store, source, None, None, false)
                .await
                .unwrap()
        );
    }
    let count: i64 =
        sqlx::query_scalar("SELECT count(*) FROM audit_events WHERE action='firmware.fetched'")
            .fetch_one(&store.database)
            .await
            .unwrap();
    assert_eq!(count, 2);
    sqlx::raw_sql("INSERT INTO sites(name) VALUES('lab');
        INSERT INTO secret_versions VALUES ('a',1,'verified',1,'fixture'),('b',1,'verified',1,'fixture');
        INSERT INTO devices(id,ip,site_id,vendor,model,role,parent_device_id,secret_id,secret_version,pinned_fingerprint,verified_serial,firmware_version)
        VALUES (1,'192.0.2.1',1,'tachyon','TNA-301','ap',NULL,'a',1,zeroblob(32),'a','1.12.3.55002'),
        (2,'192.0.2.2',1,'tachyon','TNA-303X','cpe',1,'b',1,zeroblob(32),'b','1.12.3.55002');")
        .execute(&store.database).await.unwrap();
}

/// The first ramp step gives 30 minutes from the window start, or from now in an open window.
fn assert_first_ramp(cutoff: i64, start: i64) {
    let now = jiff::Timestamp::now().as_millisecond();
    let minute = now - now.rem_euclid(60_000);
    assert!(
        [minute, minute - 60_000]
            .iter()
            .any(|anchor| start.max(*anchor) + 30 * 60_000 == cutoff),
        "cutoff {cutoff} start {start} now {now}"
    );
}

async fn schedule(store: &Store) {
    sqlx::raw_sql("INSERT INTO settings VALUES ('schedule_enabled','true'),('schedule_days','mon,tue,wed,thu,fri,sat,sun'),
    ('timezone','UTC'),('schedule_start_hour','3'),('schedule_end_hour','5');").execute(&store.database).await.unwrap();
}

#[tokio::test]
async fn preview_counts_versions_even_with_scheduling_off() {
    let dir = tempfile::tempdir().unwrap();
    let store = open(dir.path()).await;
    seed(&store).await;
    let app = router(store.clone()).layer(Extension(Admin::for_test()));
    sqlx::raw_sql(
        "UPDATE devices SET firmware_version='1.15.1 rev 55177' WHERE id=1;
         UPDATE devices SET firmware_version=NULL WHERE id=2;",
    )
    .execute(&store.database)
    .await
    .unwrap();
    let (_, preview) = call(app.clone(), "GET", PREVIEW, None).await;
    assert_eq!(preview["window"]["enabled"], false);
    assert_eq!(
        preview["concurrency"],
        json!({"requested":1,"effective":0,"reason":"disabled"})
    );
    assert_eq!(
        preview["fleet"],
        json!({"total":2,"on_target":1,"without_target":0})
    );
    schedule(&store).await;
    sqlx::query("UPDATE devices SET model='unknown' WHERE id=2")
        .execute(&store.database)
        .await
        .unwrap();
    let (_, preview) = call(app, "GET", PREVIEW, None).await;
    assert_eq!(
        preview["fleet"],
        json!({"total":2,"on_target":1,"without_target":1})
    );
    assert_eq!(preview["groups"], json!([]));
}

#[tokio::test]
async fn linear_preview_reports_requested_ceiling_and_serial_canary() {
    let dir = tempfile::tempdir().unwrap();
    let store = open(dir.path()).await;
    seed(&store).await;
    schedule(&store).await;
    sqlx::raw_sql(
        "INSERT INTO settings VALUES ('firmware_rollout_curve','linear'),('firmware_linear_concurrency','4');
         INSERT INTO sites(id,name) VALUES(2,'second site');
         INSERT INTO secret_versions VALUES ('c',1,'verified',1,'fixture'),
                ('d',1,'verified',1,'fixture'),('e',1,'verified',1,'fixture');
         INSERT INTO devices(id,ip,site_id,vendor,model,role,secret_id,secret_version,pinned_fingerprint,verified_serial,firmware_version)
         SELECT new_id, '192.0.2.' || new_id, 2, vendor, model, role, new_secret, secret_version,
                pinned_fingerprint, 'radio' || new_id, firmware_version
         FROM devices CROSS JOIN (
             SELECT 3 AS new_id, 'c' AS new_secret UNION ALL SELECT 4, 'd' UNION ALL SELECT 5, 'e'
         )
         WHERE devices.id=1;",
    )
    .execute(&store.database)
    .await
    .unwrap();
    let app = router(store.clone()).layer(Extension(Admin::for_test()));
    let (status, preview) = call(app.clone(), "GET", PREVIEW, None).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(preview["curve"]["planned"], 5);
    assert_eq!(
        preview["concurrency"],
        json!({"requested":4,"effective":1,"reason":"canary"})
    );

    let (status, queued) = call(app.clone(), "POST", AUTO, Some(json!({}))).await;
    assert_eq!(status, StatusCode::CREATED);
    sqlx::query("UPDATE settings SET value='16' WHERE key='firmware_linear_concurrency'")
        .execute(&store.database)
        .await
        .unwrap();
    let (_, updated) = call(app, "GET", PREVIEW, None).await;
    assert_eq!(updated["rollout"]["plan_digest"], queued["plan_digest"]);
    assert_eq!(updated["selection"], preview["selection"]);
    assert_eq!(updated["curve"]["planned"], 5);
    assert_eq!(
        updated["concurrency"],
        json!({"requested":16,"effective":1,"reason":"canary"})
    );
}

#[tokio::test]
async fn auto_queues_once_without_grants_or_dispatch() {
    let dir = tempfile::tempdir().unwrap();
    let store = open(dir.path()).await;
    seed(&store).await;
    let app = router(store.clone()).layer(Extension(Admin::for_test()));
    let (_, catalog) = call(app.clone(), "GET", "/api/firmware/releases", None).await;
    let family = &catalog["families"][0];
    assert_eq!(family["releases"][0]["channel"], "beta");
    assert_eq!(family["target"]["version"], "1.15.1.55177");
    assert_eq!(
        call(app.clone(), "POST", AUTO, Some(json!({}))).await.0,
        StatusCode::CONFLICT
    );
    schedule(&store).await;
    let (_, preview) = call(app.clone(), "GET", PREVIEW, None).await;
    assert_eq!(preview["groups"][0]["kind"], "cpe");
    assert_eq!(preview["groups"][0]["canary"], true);
    assert!(preview["rollout"].is_null());
    let (status, view) = call(app.clone(), "POST", AUTO, Some(json!({}))).await;
    assert_eq!(status, StatusCode::CREATED, "{view}");
    assert_eq!(view["members"][0]["device_id"], 2);
    let (status, again) = call(app.clone(), "POST", AUTO, Some(json!({}))).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(again, view);
    let (_, preview) = call(app, "GET", PREVIEW, None).await;
    assert_eq!(preview["rollout"]["armed"], false);
    let counts:(i64,i64,i64)=sqlx::query_as("SELECT (SELECT count(*) FROM firmware_approvals),(SELECT count(*) FROM armed_grants),(SELECT count(*) FROM firmware_attempts)").fetch_one(&store.database).await.unwrap();
    assert_eq!(counts, (1, 0, 0));
    assert_eq!(preview["curve"]["planned"], 1);
    assert_eq!(view["members"].as_array().unwrap().len(), 1);
}

#[tokio::test]
async fn missing_weather_zip_blocks_scheduled_preview_and_creation() {
    let dir = tempfile::tempdir().unwrap();
    let store = open(dir.path()).await;
    seed(&store).await;
    schedule(&store).await;
    sqlx::query("INSERT INTO settings VALUES ('weather_check_enabled', 'true')")
        .execute(&store.database)
        .await
        .unwrap();
    let app = router(store.clone()).layer(Extension(Admin::for_test()));
    let (status, preview) = call(app.clone(), "GET", PREVIEW, None).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(preview["groups"][0]["planned_count"], 0);
    assert_eq!(preview["curve"]["planned"], 0);
    assert_eq!(
        preview["concurrency"],
        json!({"requested":1,"effective":0,"reason":"blocked"})
    );
    let (status, body) = call(app, "POST", AUTO, Some(json!({}))).await;
    assert_eq!(status, StatusCode::CONFLICT);
    assert_eq!(body["detail"], preview["blocked_reason"]);
    let count: i64 = sqlx::query_scalar("SELECT count(*) FROM firmware_rollouts")
        .fetch_one(&store.database)
        .await
        .unwrap();
    assert_eq!(count, 0);
}

#[tokio::test]
async fn confirmation_stop_and_rollback_protect_approvals() {
    let dir = tempfile::tempdir().unwrap();
    let store = open(dir.path()).await;
    seed(&store).await;
    schedule(&store).await;
    let app = router(store.clone()).layer(Extension(Admin::for_test()));
    sqlx::query("UPDATE devices SET firmware_version='1.16.0.1'")
        .execute(&store.database)
        .await
        .unwrap();
    let (_, releases) = call(app.clone(), "GET", "/api/firmware/releases", None).await;
    let family = &releases["families"][0];
    assert_eq!(family["releases"][1]["requires_downgrade"], true);
    assert_eq!(family["target"]["downgrade_confirmed"], false);
    let mut pin = json!({"vendor":"tachyon","family":"tna-30x","version":"1.15.1.55177"});
    let (status, detail) = call(app.clone(), "POST", TARGETS, Some(pin.clone())).await;
    assert_eq!(status, StatusCode::CONFLICT);
    assert_eq!(detail["code"], "downgrade_requires_confirmation");
    pin["allow_downgrade"] = json!(true);
    assert_eq!(
        call(app.clone(), "POST", TARGETS, Some(pin.clone()))
            .await
            .1["target"]["pinned"],
        true
    );
    sqlx::query("UPDATE config_stop SET actor='admin',reason='test',stopped_at=1")
        .execute(&store.database)
        .await
        .unwrap();
    assert_eq!(
        call(app.clone(), "POST", AUTO, Some(json!({}))).await.1["detail"],
        "Global Stop is active."
    );
    sqlx::raw_sql("UPDATE config_stop SET actor=NULL,reason=NULL,stopped_at=NULL;
    CREATE TRIGGER reject_plan BEFORE INSERT ON firmware_rollouts BEGIN SELECT RAISE(ABORT,'reject'); END;").execute(&store.database).await.unwrap();
    assert_eq!(
        call(app.clone(), "POST", AUTO, Some(json!({}))).await.1["detail"],
        "Cannot queue this rollout."
    );
    let count: i64 = sqlx::query_scalar("SELECT count(*) FROM firmware_approvals")
        .fetch_one(&store.database)
        .await
        .unwrap();
    assert_eq!(count, 0);
    pin["version"] = Value::Null;
    assert_eq!(
        call(app.clone(), "POST", TARGETS, Some(pin)).await.1["target"]["pinned"],
        false
    );
    assert_eq!(
        call(app, "POST", AUTO, Some(json!({}))).await.1["detail"],
        "No eligible radios."
    );
}

#[tokio::test]
async fn shutdown_interrupts_the_initial_wait() {
    let dir = tempfile::tempdir().unwrap();
    let store = open(dir.path()).await;
    let (stop, receiver) = watch::channel(false);
    let worker = store.sync_releases(Arc::new(RwLock::new(())), receiver);
    let signal = async {
        tokio::task::yield_now().await;
        stop.send_replace(true);
    };
    tokio::time::timeout(Duration::from_secs(1), async {
        tokio::join!(worker, signal);
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn scheduled_sync_failures_audit_and_stale_alerts_survive_restart() {
    let dir = tempfile::tempdir().unwrap();
    let store = open(dir.path()).await;
    let old = jiff::Timestamp::now().as_second() - SYNC_STALE_SECONDS - 1;
    sqlx::query("INSERT INTO settings(key,value) VALUES('firmware.last_checked_at',?)")
        .bind(old.to_string())
        .execute(&store.database)
        .await
        .unwrap();

    scheduled_sync_failed(&store, &Error::Vendor, None)
        .await
        .unwrap();
    store.database.close().await;
    drop(store);
    let store = open(dir.path()).await;
    scheduled_sync_failed(&store, &Error::Vendor, None)
        .await
        .unwrap();
    let counts: (i64, i64) = sqlx::query_as(
        "SELECT (SELECT count(*) FROM audit_events WHERE action='firmware.sync_failed'),\
                (SELECT count(*) FROM audit_events WHERE action='firmware.sync_stale')",
    )
    .fetch_one(&store.database)
    .await
    .unwrap();
    assert_eq!(counts, (2, 1));

    let now = jiff::Timestamp::now().as_second();
    record_sync_success(&store, now).await.unwrap();
    let checked: String =
        sqlx::query_scalar("SELECT value FROM settings WHERE key='firmware.last_checked_at'")
            .fetch_one(&store.database)
            .await
            .unwrap();
    assert_eq!(checked, now.to_string());
    let stale_state: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM settings WHERE key IN ('firmware.sync_failure_started_at','firmware.sync_stale_alerted_at')",
    )
    .fetch_one(&store.database)
    .await
    .unwrap();
    assert_eq!(stale_state, 0);
}

#[tokio::test]
async fn first_failure_starts_the_stale_clock_without_claiming_success() {
    let dir = tempfile::tempdir().unwrap();
    let store = open(dir.path()).await;
    scheduled_sync_failed(&store, &Error::Vendor, None)
        .await
        .unwrap();
    let first: (i64, i64, i64) = sqlx::query_as(
        "SELECT (SELECT count(*) FROM audit_events WHERE action='firmware.sync_failed'),
                (SELECT count(*) FROM audit_events WHERE action='firmware.sync_stale'),
                (SELECT count(*) FROM settings WHERE key='firmware.last_checked_at')",
    )
    .fetch_one(&store.database)
    .await
    .unwrap();
    assert_eq!(first, (1, 0, 0));
    sqlx::query("UPDATE settings SET value=? WHERE key='firmware.sync_failure_started_at'")
        .bind((jiff::Timestamp::now().as_second() - SYNC_STALE_SECONDS).to_string())
        .execute(&store.database)
        .await
        .unwrap();
    scheduled_sync_failed(&store, &Error::Vendor, None)
        .await
        .unwrap();
    let stale: i64 =
        sqlx::query_scalar("SELECT count(*) FROM audit_events WHERE action='firmware.sync_stale'")
            .fetch_one(&store.database)
            .await
            .unwrap();
    assert_eq!(stale, 1);
}

#[tokio::test]
async fn cutoff_freezes_scheduled_rollout_and_preview_uses_current_schedule() {
    let dir = tempfile::tempdir().unwrap();
    let store = open(dir.path()).await;
    seed(&store).await;
    schedule(&store).await;
    sqlx::query("INSERT INTO settings VALUES ('firmware_rollout_curve','all')")
        .execute(&store.database)
        .await
        .unwrap();
    let app = router(store.clone()).layer(Extension(Admin::for_test()));
    let (status, rollout_json) = call(app.clone(), "POST", AUTO, Some(json!({}))).await;
    assert_eq!(status, StatusCode::CREATED, "{rollout_json}");
    assert_eq!(rollout_json["members"].as_array().unwrap().len(), 2);
    let id = rollout_json["id"].as_i64().unwrap();
    let rollout = crate::firmware::rollout::load(&store.database, id)
        .await
        .unwrap();
    assert_eq!(rollout.ramp_ordinal, 1);
    // A new artifact has no verified window. The first ramp step limits the cutoff.
    assert_first_ramp(rollout.cutoff_utc_ms, rollout.start_utc_ms.unwrap());
    store.database.close().await;
    drop(store);
    let store = open(dir.path()).await;
    let app = router(store.clone()).layer(Extension(Admin::for_test()));
    let restarted = crate::firmware::rollout::load(&store.database, id)
        .await
        .unwrap();
    assert_eq!(restarted.cutoff_utc_ms, rollout.cutoff_utc_ms);
    let decision = crate::firmware::rollout::next_dispatch(
        &store.database,
        id,
        rollout.cutoff_utc_ms,
        false,
        true,
    )
    .await
    .unwrap();
    assert!(
        matches!(decision, crate::firmware::rollout::Decision::Held { reason, .. } if reason == "cutoff")
    );
    let attempts: i64 = sqlx::query_scalar("SELECT count(*) FROM firmware_attempts")
        .fetch_one(&store.database)
        .await
        .unwrap();
    assert_eq!(attempts, 0);

    sqlx::raw_sql(
        "UPDATE devices SET firmware_version='1.15.1.55177' WHERE id=1;
        UPDATE settings SET value='4' WHERE key='schedule_start_hour';
        UPDATE settings SET value='6' WHERE key='schedule_end_hour';",
    )
    .execute(&store.database)
    .await
    .unwrap();
    let (_, preview) = call(app, "GET", PREVIEW, None).await;
    assert!(preview["rollout"].is_null());
    assert_eq!(preview["groups"].as_array().unwrap().len(), 1);
    assert_eq!(preview["groups"][0]["model"], "TNA-303X");
}

#[tokio::test]
async fn corrupt_artifact_and_changed_membership_fail_closed() {
    let dir = tempfile::tempdir().unwrap();
    let store = open(dir.path()).await;
    seed(&store).await;
    schedule(&store).await;
    sqlx::query("INSERT INTO settings VALUES ('firmware_rollout_curve','all')")
        .execute(&store.database)
        .await
        .unwrap();
    let app = router(store.clone()).layer(Extension(Admin::for_test()));
    let sha = hex_digest(Sha256::new_with_prefix(b"abc"));
    let path = store.directory.join(sha);
    std::fs::write(&path, b"bad").unwrap();
    assert_eq!(
        call(app.clone(), "POST", AUTO, Some(json!({}))).await.0,
        StatusCode::CONFLICT
    );
    std::fs::write(&path, b"abc").unwrap();
    let (status, created) = call(app.clone(), "POST", AUTO, Some(json!({}))).await;
    assert_eq!(status, StatusCode::CREATED);
    let id = created["id"].as_i64().unwrap();
    let rollout = crate::firmware::rollout::load(&store.database, id)
        .await
        .unwrap();
    let ready = || crate::firmware::rollout::web::plan_artifacts_ready(&store, &rollout);
    assert!(ready().await);
    // A queued digest that is lost or replaced before the window starts blocks the first claim.
    std::fs::remove_file(&path).unwrap();
    assert!(!ready().await);
    std::fs::write(&path, b"bad").unwrap();
    assert!(!ready().await);
    std::fs::write(&path, b"abc").unwrap();
    let beta = json!({"vendor":"tachyon","family":"tna-30x","version":"1.15.2.55273"});
    call(app.clone(), "POST", TARGETS, Some(beta)).await;
    assert!(!ready().await);
    let follow = json!({"vendor":"tachyon","family":"tna-30x","version":null});
    call(app.clone(), "POST", TARGETS, Some(follow)).await;
    assert!(ready().await);
    sqlx::query("UPDATE devices SET verified_serial=NULL WHERE id=1")
        .execute(&store.database)
        .await
        .unwrap();
    let (status, preview) = call(app.clone(), "GET", PREVIEW, None).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(preview["window"]["enabled"], true);
    assert!(preview["rollout"].is_null());
    let groups = preview["groups"].as_array().unwrap();
    assert_eq!(groups.len(), 2);
    assert!(
        groups
            .iter()
            .all(|group| group["canary"] == false && group["blocked_reason"].is_string())
    );
    assert_eq!(
        call(app, "POST", AUTO, Some(json!({}))).await.0,
        StatusCode::CONFLICT
    );
}

#[tokio::test]
async fn disabled_feed_blocks_cached_auto_follow_but_keeps_local_pin() {
    let dir = tempfile::tempdir().unwrap();
    let store = open(dir.path()).await;
    seed(&store).await;
    schedule(&store).await;
    let app = router(store.clone()).layer(Extension(Admin::for_test()));
    let (status, created) = call(app, "POST", AUTO, Some(json!({}))).await;
    assert_eq!(status, StatusCode::CREATED);
    let rollout = crate::firmware::rollout::load(&store.database, created["id"].as_i64().unwrap())
        .await
        .unwrap();
    store.database.close().await;

    let store = open_with_feeds(dir.path(), Feeds::new(&[Feed::WAVE_FEED])).await;
    let app = router(store.clone()).layer(Extension(Admin::for_test()));
    let (_, preview) = call(app.clone(), "GET", PREVIEW, None).await;
    assert_eq!(preview["fleet"]["without_target"], 2);
    assert_eq!(
        preview["groups"][0]["blocked_reason"],
        "Firmware feed is disabled. Pin a local image."
    );
    assert_eq!(
        call(app.clone(), "POST", AUTO, Some(json!({}))).await.0,
        StatusCode::CONFLICT
    );
    assert!(!crate::firmware::rollout::web::plan_artifacts_ready(&store, &rollout).await);

    let pin = json!({"vendor":"tachyon","family":"tna-30x","version":"1.15.1.55177"});
    let (status, pinned) = call(app.clone(), "POST", TARGETS, Some(pin)).await;
    assert_eq!(status, StatusCode::OK, "{pinned}");
    assert_eq!(pinned["target"]["pinned"], true);
    let (_, preview) = call(app, "GET", PREVIEW, None).await;
    assert_eq!(preview["fleet"]["without_target"], 0);
    assert!(crate::firmware::rollout::web::plan_artifacts_ready(&store, &rollout).await);
}

#[tokio::test]
async fn overview_reads_completed_attempts_without_creating_a_plan() {
    let dir = tempfile::tempdir().unwrap();
    let store = open(dir.path()).await;
    seed(&store).await;
    schedule(&store).await;
    sqlx::query(
        "INSERT INTO firmware_attempts
          (device_id, artifact_sha256, model, starting_version, target_version, state, created_at)
         SELECT 1, sha256, 'TNA-301', '1', '2', 'succeeded', datetime('now','-240 seconds')
         FROM firmware_artifacts LIMIT 1",
    )
    .execute(&store.database)
    .await
    .unwrap();
    let app = router(store.clone()).layer(Extension(Admin::for_test()));
    let (status, view) = call(app, "GET", "/api/firmware/overview", None).await;
    assert_eq!(status, StatusCode::OK);
    assert!(view.get("ramp_minutes").is_none());
    assert_eq!(view["seconds_per_update"], 240.0);
    assert_eq!(view["hourly"][0][1], 1);
    assert_eq!(view["hourly"][0][3], 0);
    assert!(view["windows"].as_array().unwrap().len() >= 365);
    let count: i64 = sqlx::query_scalar("SELECT count(*) FROM firmware_rollouts")
        .fetch_one(&store.database)
        .await
        .unwrap();
    assert_eq!(count, 0);
}

#[tokio::test]
async fn automatic_windows_keep_the_reserve_and_use_verified_history() {
    let dir = tempfile::tempdir().unwrap();
    let store = open(dir.path()).await;
    seed(&store).await;
    schedule(&store).await;
    let app = router(store.clone()).layer(Extension(Admin::for_test()));
    let (_, preview) = call(app.clone(), "GET", PREVIEW, None).await;
    let win = &preview["window"];
    let start = win["start_utc_ms"].as_i64().unwrap();
    assert_first_ramp(win["cutoff_utc_ms"].as_i64().unwrap(), start);
    assert_eq!(preview["curve"]["planned"], 1);
    assert_eq!(preview["groups"][0]["planned_count"], 1);
    assert_eq!(preview["groups"][1]["planned_count"], 0);
    let (_, created) = call(app.clone(), "POST", AUTO, Some(json!({}))).await;
    assert_eq!(created["members"].as_array().unwrap().len(), 1);
    sqlx::raw_sql(
        "INSERT INTO firmware_attempts(device_id,artifact_sha256,model,starting_version,target_version,state,outcome)
         SELECT device_id,artifact_sha256,model,starting_version,target_version,'succeeded','verified'
         FROM firmware_rollout_devices;
         UPDATE firmware_rollout_devices SET attempt_id=last_insert_rowid(),status='succeeded';
         UPDATE firmware_rollouts SET status='cancelled';",
    ).execute(&store.database).await.unwrap();
    let (_, cancelled) = call(app.clone(), "GET", PREVIEW, None).await;
    let next = cancelled["window"]["start_utc_ms"].as_i64().unwrap();
    assert!(next > start);
    assert_eq!(cancelled["curve"]["planned"], 1);
    // A cancelled window is not verified history. The first ramp step still applies.
    assert_eq!(cancelled["window"]["cutoff_utc_ms"], next + 30 * 60_000);
    sqlx::query("UPDATE firmware_rollouts SET status='complete'")
        .execute(&store.database)
        .await
        .unwrap();
    let (_, completed) = call(app.clone(), "GET", PREVIEW, None).await;
    assert_eq!(completed["curve"]["planned"], 2);
    assert_eq!(
        completed["window"]["window_key"],
        cancelled["window"]["window_key"]
    );
    // One completed verified window moves the artifact to the second ramp step.
    assert_eq!(completed["window"]["cutoff_utc_ms"], next + 105 * 60_000);
    sqlx::query("UPDATE firmware_rollout_devices SET artifact_sha256=?")
        .bind("b".repeat(64))
        .execute(&store.database)
        .await
        .unwrap();
    let (_, changed) = call(app, "GET", PREVIEW, None).await;
    assert_eq!(changed["curve"]["planned"], 1);
    assert_eq!(changed["window"]["cutoff_utc_ms"], next + 30 * 60_000);
}
mod cambium_source;
mod wave_source;

async fn seed_cambium_stepping_stone(store: &Store) -> serde_json::Value {
    seed(store).await;
    schedule(store).await;
    sqlx::raw_sql(
        "UPDATE devices SET vendor='cambium', model='ePMP AC',
             firmware_version=CASE id WHEN 1 THEN '4.6.2STA' ELSE '5.11.1' END,
             measured_status='online', observed_at=unixepoch();
         UPDATE firmware_artifacts SET filename='epmp-ac-4.8.0-r1-20000101-image.tar.gz'
             WHERE sha256=(SELECT sha256 FROM firmware_releases WHERE channel='stable');
         UPDATE firmware_artifacts SET filename='epmp-ac-5.12.0-r1-20000101-image.tar.gz'
             WHERE sha256=(SELECT sha256 FROM firmware_releases WHERE channel='beta');
         UPDATE firmware_releases SET vendor='cambium', family='epmp-ac',
             version=CASE channel WHEN 'stable' THEN '4.8.0' ELSE '5.12.0' END,
             channel='stable';",
    )
    .execute(&store.database)
    .await
    .unwrap();
    json!({"vendor":"cambium","family":"epmp-ac","version":"4.8.0","allow_downgrade":false})
}

#[tokio::test]
async fn mixed_cambium_versions_pin_and_plan_only_the_upgrade() {
    let dir = tempfile::tempdir().unwrap();
    let store = open(dir.path()).await;
    let pin = seed_cambium_stepping_stone(&store).await;
    let app = router(store.clone()).layer(Extension(Admin::for_test()));

    let (status, family) = call(app.clone(), "POST", TARGETS, Some(pin)).await;
    assert_eq!(status, StatusCode::OK, "{family}");
    assert_eq!(family["latest_stable"]["version"], "5.12.0");
    assert_eq!(family["target"]["version"], "4.8.0");
    assert_eq!(family["target"]["pinned"], true);
    assert_eq!(family["target"]["downgrade_confirmed"], false);
    assert_eq!(family["releases"][1]["requires_downgrade"], false);

    let (status, preview) = call(app.clone(), "GET", PREVIEW, None).await;
    assert_eq!(status, StatusCode::OK, "{preview}");
    assert_eq!(preview["groups"][0]["running_version"], "4.6.2STA");
    assert_eq!(preview["groups"][0]["planned_count"], 1);
    assert_eq!(preview["groups"][1]["running_version"], "5.11.1");
    assert_eq!(preview["groups"][1]["planned_count"], 0);

    let (status, rollout) = call(app, "POST", AUTO, Some(json!({}))).await;
    assert_eq!(status, StatusCode::CREATED, "{rollout}");
    let members = rollout["members"].as_array().unwrap();
    assert_eq!(members.len(), 1);
    assert_eq!(members[0]["device_id"], 1);
}

#[tokio::test]
async fn cambium_downgrade_requires_confirmation_without_an_online_upgrade() {
    let dir = tempfile::tempdir().unwrap();
    let store = open(dir.path()).await;
    let mut pin = seed_cambium_stepping_stone(&store).await;
    let app = router(store.clone()).layer(Extension(Admin::for_test()));

    for (running, status) in [
        ("4.6.2STA", "offline"),
        ("4.8", "online"),
        ("5.10.3", "online"),
    ] {
        sqlx::query("UPDATE devices SET firmware_version=?, measured_status=? WHERE id=1")
            .bind(running)
            .bind(status)
            .execute(&store.database)
            .await
            .unwrap();
        let (status, error) = call(app.clone(), "POST", TARGETS, Some(pin.clone())).await;
        assert_eq!(status, StatusCode::CONFLICT, "{error}");
        assert_eq!(error["code"], "downgrade_requires_confirmation");
    }

    pin["allow_downgrade"] = json!(true);
    let (status, family) = call(app, "POST", TARGETS, Some(pin)).await;
    assert_eq!(status, StatusCode::OK, "{family}");
    assert_eq!(family["target"]["downgrade_confirmed"], true);
}

#[tokio::test]
async fn cadence_filters_only_recent_successes_and_override_stays_with_pin() {
    let dir = tempfile::tempdir().unwrap();
    let store = open(dir.path()).await;
    seed(&store).await;
    schedule(&store).await;
    let app = router(store.clone()).layer(Extension(Admin::for_test()));
    sqlx::raw_sql(
        "INSERT INTO settings VALUES ('firmware_rollout_curve','linear');
         INSERT INTO firmware_approvals(sha256,vendor,model,running_version,target_version)
         SELECT sha256,vendor,'TNA-301','1.12.3.55002',version FROM firmware_releases WHERE channel='stable';
         INSERT INTO firmware_attempts(device_id,artifact_sha256,model,starting_version,target_version,state,updated_at)
         SELECT 1,sha256,'TNA-301','old','new',state,stamp FROM firmware_releases
         CROSS JOIN (SELECT 'succeeded' state,'2000-01-01T00:00:00Z' stamp
                     UNION ALL SELECT 'succeeded',strftime('%Y-%m-%dT%H:%M:%fZ','now')
                     UNION ALL SELECT 'failed','2100-01-01T00:00:00Z') WHERE channel='stable'",
    ).execute(&store.database).await.unwrap();
    let mut pin = json!({"vendor":"tachyon","family":"tna-30x","version":"1.15.1.55177",
        "min_days_between_updates":90,"allow_downgrade":true});
    let (status, family) = call(app.clone(), "POST", TARGETS, Some(pin.clone())).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(family["min_days_between_updates"], 90);
    let (_, preview) = call(app.clone(), "GET", PREVIEW, None).await;
    assert_eq!(preview["curve"]["planned"], 1);
    assert!(preview["groups"].as_array().unwrap().iter().any(|group| {
        group["blocked_reason"]
            .as_str()
            .is_some_and(|r| r.starts_with("90d cadence"))
    }));
    let request = json!({"sha256":family["target"]["sha256"], "device_ids":[1],
        "scheduled":true, "ramp_ordinal":1});
    let (status, error) = call(app.clone(), "POST", "/api/firmware/rollouts", Some(request)).await;
    assert_eq!(status, StatusCode::CONFLICT);
    assert!(
        error["detail"].as_str().unwrap().contains("90d cadence"),
        "{error}"
    );
    pin["security_override"] = json!(true);
    pin.as_object_mut()
        .unwrap()
        .remove("min_days_between_updates");
    let (_, family) = call(app.clone(), "POST", TARGETS, Some(pin.clone())).await;
    assert_eq!(family["target"]["security_override"], true);
    assert_eq!(family["min_days_between_updates"], 90);
    assert_eq!(
        call(app.clone(), "GET", PREVIEW, None).await.1["curve"]["planned"],
        2
    );
    pin["version"] = Value::Null;
    assert_eq!(
        call(app.clone(), "POST", TARGETS, Some(pin.clone()))
            .await
            .0,
        StatusCode::CONFLICT
    );
    pin.as_object_mut().unwrap().remove("security_override");
    let (_, family) = call(app.clone(), "POST", TARGETS, Some(pin.clone())).await;
    assert_eq!(family["target"]["security_override"], false);
    assert_eq!(family["min_days_between_updates"], 90);
    pin["min_days_between_updates"] = json!(366);
    assert_eq!(
        call(app, "POST", TARGETS, Some(pin)).await.0,
        StatusCode::CONFLICT
    );
}
