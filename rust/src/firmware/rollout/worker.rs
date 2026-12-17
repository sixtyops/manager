//! Background scheduled firmware rollout worker.
//!
//! Ticks on an interval and dispatches only scheduled rollouts that are
//! inside their server-resolved window, under a live `YubiKey` grant from
//! an enabled admin. Dispatch goes through the same single rollout
//! executor as HTTP `POST /step` (`super::web::advance_rollout`).
//! Global Stop, an unopened window, a missing grant, or cutoff never
//! touch a radio.

use std::{future::Future, time::Duration};

use axum::{Json, http::StatusCode};
use jiff::Timestamp;
use serde_json::Value;
use tokio::{sync::watch, time::MissedTickBehavior};

use crate::auth::Admin;

use super::super::Store;
use super::Status;

/// Number of consecutive dispatch errors that raises an operator alert
/// through the off-box audit and syslog path.
const FAILURE_ALERT_THRESHOLD: u32 = 3;
const WEATHER_UNAVAILABLE_ALERT_THRESHOLD: u32 = 3;

/// Persistent worker state carried across ticks.
#[derive(Debug, Default)]
struct WorkerState {
    consecutive_failures: u32,
    consecutive_weather_unavailable: u32,
}

#[derive(sqlx::FromRow)]
struct Candidate {
    id: i64,
    status: String,
    plan_digest: String,
    window_key: String,
    start_utc_ms: Option<i64>,
    cutoff_utc_ms: i64,
}

/// Spawn the scheduled rollout worker when enabled.
pub(crate) fn spawn(
    enabled: bool,
    store: Store,
    stop: watch::Receiver<bool>,
) -> Option<tokio::task::JoinHandle<()>> {
    enabled.then(|| tokio::spawn(async move { run_loop(store, stop).await }))
}

async fn run_loop(store: Store, mut stop: watch::Receiver<bool>) {
    let mut tick = tokio::time::interval(Duration::from_secs(15));
    tick.set_missed_tick_behavior(MissedTickBehavior::Skip);
    let mut state = WorkerState::default();
    loop {
        if *stop.borrow() {
            return;
        }
        tokio::select! {
            biased;
            _ = stop.changed() => return,
            _ = tick.tick() => {
                run_once(&store, Timestamp::now().as_millisecond(), &mut state).await;
            }
        }
    }
}

/// One worker tick at `now_utc_ms`, dispatching through the shared executor.
async fn run_once(store: &Store, now_utc_ms: i64, state: &mut WorkerState) {
    let dispatch_store = store.clone();
    run_once_with(store, now_utc_ms, state, |admin, id, max_concurrent| {
        let dispatch_store = dispatch_store.clone();
        async move {
            super::web::advance_rollout(&dispatch_store, &admin, id, max_concurrent).await
        }
    })
    .await;
}

async fn record_audit(store: &Store, admin: &Admin, action: &str, id: i64) {
    let result = async {
        let mut tx = store.database.begin_with("BEGIN IMMEDIATE").await?;
        admin.record(&mut tx, action, id).await?;
        tx.commit().await?;
        Ok::<(), sqlx::Error>(())
    }
    .await;
    if let Err(error) = result {
        tracing::warn!(
            rollout_id = id,
            action,
            error = ?error,
            "firmware_rollout_worker.audit_failed"
        );
    }
}

async fn handle_dispatch_result(
    store: &Store,
    state: &mut WorkerState,
    audit_admin: &Admin,
    id: i64,
    result: Result<(), (StatusCode, Json<Value>)>,
) {
    match result {
        Ok(()) => {
            state.consecutive_failures = 0;
            state.consecutive_weather_unavailable = 0;
            match super::load(&store.database, id).await {
                Ok(rollout) if rollout.status == Status::Complete => {
                    tracing::info!(rollout_id = id, "firmware_worker.rollout_completed");
                    record_audit(store, audit_admin, "firmware.worker.rollout_completed", id).await;
                }
                Ok(rollout) if rollout.status == Status::Held => {
                    tracing::warn!(rollout_id = id, "firmware_worker.rollout_held");
                    record_audit(store, audit_admin, "firmware.worker.alert", id).await;
                }
                Ok(_) => {}
                Err(error) => {
                    tracing::warn!(
                        rollout_id = id,
                        error = ?error,
                        "firmware_rollout_worker.status_reload_failed"
                    );
                }
            }
        }
        Err((_, body)) if body.0["weather_hold"].as_bool() == Some(true) => {
            state.consecutive_failures = 0;
            if body.0["weather_unavailable"].as_bool() == Some(true) {
                state.consecutive_weather_unavailable =
                    state.consecutive_weather_unavailable.saturating_add(1);
                if state.consecutive_weather_unavailable == WEATHER_UNAVAILABLE_ALERT_THRESHOLD {
                    record_audit(
                        store,
                        audit_admin,
                        "firmware.worker.weather_unavailable",
                        id,
                    )
                    .await;
                }
            } else {
                state.consecutive_weather_unavailable = 0;
            }
        }
        Err(error) => {
            state.consecutive_weather_unavailable = 0;
            tracing::warn!(
                rollout_id = id,
                status = error.0.as_u16(),
                "firmware_rollout_worker.step_failed"
            );
            state.consecutive_failures = state.consecutive_failures.saturating_add(1);
            if state.consecutive_failures >= FAILURE_ALERT_THRESHOLD {
                tracing::error!(
                    rollout_id = id,
                    consecutive_failures = state.consecutive_failures,
                    threshold = FAILURE_ALERT_THRESHOLD,
                    "firmware_worker.failure_threshold_reached"
                );
                record_audit(store, audit_admin, "firmware.worker.alert", id).await;
            }
        }
    }
}

async fn run_once_with<F, Fut>(store: &Store, now_utc_ms: i64, state: &mut WorkerState, mut step: F)
where
    F: FnMut(Admin, i64, usize) -> Fut,
    Fut: Future<Output = Result<(), (StatusCode, Json<Value>)>>,
{
    let stopped = {
        let mut conn = match store.database.acquire().await {
            Ok(conn) => conn,
            Err(error) => {
                tracing::error!(error = ?error, "firmware_rollout_worker.stop_check_failed");
                return;
            }
        };
        match crate::stop::stopped(&mut conn).await {
            Ok(stopped) => stopped,
            Err(error) => {
                tracing::error!(error = ?error, "firmware_rollout_worker.stop_check_failed");
                return;
            }
        }
    };
    if stopped {
        return;
    }
    let candidates: Vec<Candidate> = match sqlx::query_as(
        "SELECT id, status, plan_digest, window_key, start_utc_ms, cutoff_utc_ms \
         FROM firmware_rollouts WHERE scheduled = 1 AND status IN ('queued', 'running') \
         ORDER BY id ASC",
    )
    .fetch_all(&store.database)
    .await
    {
        Ok(candidates) => candidates,
        Err(error) => {
            tracing::error!(error = ?error, "firmware_rollout_worker.candidates_failed");
            return;
        }
    };
    for candidate in candidates {
        let Some(start_utc_ms) = candidate.start_utc_ms else {
            continue;
        };
        if now_utc_ms < start_utc_ms {
            continue;
        }
        if now_utc_ms >= candidate.cutoff_utc_ms {
            if let Err(error) =
                super::next_dispatch(&store.database, candidate.id, now_utc_ms, false, false).await
            {
                tracing::warn!(
                    rollout_id = candidate.id,
                    error = ?error,
                    "firmware_rollout_worker.cutoff_hold_failed"
                );
            }
            continue;
        }
        let admin = match Admin::for_armed_rollout(
            &store.database,
            candidate.id,
            &candidate.plan_digest,
            &candidate.window_key,
            candidate.status == "queued",
        )
        .await
        {
            Ok(admin) => admin,
            Err(error) => {
                tracing::warn!(
                    rollout_id = candidate.id,
                    error = ?error,
                    "firmware_rollout_worker.admin_resolve_failed"
                );
                continue;
            }
        };
        let Some(admin) = admin else {
            continue;
        };
        // Scheduled dispatch is strictly serial for every ramp ordinal:
        // one ordered device write and recovery at a time.
        let max_concurrent = 1;
        let audit_admin = admin.clone();
        let result = step(admin, candidate.id, max_concurrent).await;
        handle_dispatch_result(store, state, &audit_admin, candidate.id, result).await;
    }
}

#[cfg(test)]
mod tests {
    use std::{
        collections::HashSet,
        net::IpAddr,
        str::FromStr,
        sync::{Arc, Mutex},
        time::Duration,
    };

    use tokio::sync::watch;

    use super::*;
    use crate::{
        bootstrap::storage::Database,
        firmware::rollout::{Evidence, Kind, Target, create_scheduled},
        recovery::SecretStore,
    };

    const WINDOW_KEY: &str = "sched:2026-12-15T03:00..04:00@America/Chicago";
    // 03:00 in America/Chicago (CST) on 2026-12-15 is 09:00Z.
    const START_UTC_MS: &str = "2026-12-15T09:00:00Z";
    // Admission reserve closes the window at 03:45 local, 09:45Z.
    const CUTOFF_UTC_MS: &str = "2026-12-15T09:45:00Z";

    fn at(utc: &str) -> i64 {
        utc.parse::<Timestamp>().unwrap().as_millisecond()
    }

    struct Fixture {
        _root: tempfile::TempDir,
        store: Store,
        rollout_id: i64,
        user_id: i64,
        key_id: i64,
    }

    async fn fixture(ramp_ordinal: i64, armed: bool) -> Fixture {
        let root = tempfile::tempdir().unwrap();
        let db_path = root.path().join("data/manager.db");
        let database = Database::open(&db_path).await.unwrap();
        let recovery = SecretStore::open(
            database.pool().clone(),
            root.path().join("keys"),
            root.path().join("backups"),
        )
        .await
        .unwrap();
        let store = Store::open(recovery, &db_path).await.unwrap();
        let evidence = vec![Evidence {
            vendor: "tachyon".into(),
            model: "TNA-301".into(),
            sha256: "a".repeat(64),
            target_version: "1.15.1.55177".into(),
        }];
        let target = Target {
            device_id: 1,
            site_id: 1,
            kind: Kind::Cpe,
            ip: IpAddr::from_str("192.0.2.10").unwrap(),
            parent_ip: None,
            family: "tna-30x".into(),
            vendor: "tachyon".into(),
            model: "TNA-301".into(),
            sha256: "a".repeat(64),
            starting_version: "1.15.0.55170".into(),
            version: "1.15.1.55177".into(),
        };
        let rollout_id = create_scheduled(
            &store.database,
            WINDOW_KEY,
            at(CUTOFF_UTC_MS),
            ramp_ordinal,
            true,
            Some(at(START_UTC_MS)),
            &evidence,
            &HashSet::new(),
            vec![target],
        )
        .await
        .unwrap();
        let user_id: i64 = sqlx::query_scalar(
            "INSERT INTO users (username, password_hash, role) \
             VALUES ('window-admin', '', 'admin') RETURNING id",
        )
        .fetch_one(&store.database)
        .await
        .unwrap();
        let key_id: i64 = sqlx::query_scalar(
            "INSERT INTO hardware_keys (user_id, credential_id, public_key_sec1, label) \
             VALUES (?, ?, ?, 'k') RETURNING id",
        )
        .bind(user_id)
        .bind(vec![5u8; 16])
        .bind(vec![6u8; 65])
        .fetch_one(&store.database)
        .await
        .unwrap();
        if armed {
            let plan_digest: String =
                sqlx::query_scalar("SELECT plan_digest FROM firmware_rollouts WHERE id=?")
                    .bind(rollout_id)
                    .fetch_one(&store.database)
                    .await
                    .unwrap();
            sqlx::query(
                "INSERT INTO armed_grants \
                 (plan_digest, window_key, key_id, user_id, sign_count, armed_at, expires_at) \
                 VALUES (?, ?, ?, ?, 1, unixepoch(), unixepoch() + 86400)",
            )
            .bind(plan_digest)
            .bind(WINDOW_KEY)
            .bind(key_id)
            .bind(user_id)
            .execute(&store.database)
            .await
            .unwrap();
        }
        Fixture {
            _root: root,
            store,
            rollout_id,
            user_id,
            key_id,
        }
    }

    async fn run_recorded(store: &Store, now_utc_ms: i64) -> Vec<(String, i64, usize)> {
        let calls = Arc::new(Mutex::new(Vec::new()));
        let recorded = Arc::clone(&calls);
        let mut state = WorkerState::default();
        run_once_with(
            store,
            now_utc_ms,
            &mut state,
            move |admin, id, max_concurrent| {
                let recorded = Arc::clone(&recorded);
                async move {
                    recorded.lock().unwrap().push((
                        admin.username().to_owned(),
                        id,
                        max_concurrent,
                    ));
                    Ok(())
                }
            },
        )
        .await;
        calls.lock().unwrap().clone()
    }

    async fn audit_actions(store: &Store, id: i64) -> Vec<String> {
        sqlx::query_scalar(
            "SELECT action FROM audit_events \
             WHERE target=? AND action LIKE 'firmware.worker.%' ORDER BY rowid",
        )
        .bind(id.to_string())
        .fetch_all(&store.database)
        .await
        .unwrap()
    }

    async fn run_with_resulting_status(store: &Store, now_utc_ms: i64, new_status: &str) {
        let dispatch_store = store.clone();
        let new_status = new_status.to_owned();
        let mut state = WorkerState::default();
        run_once_with(store, now_utc_ms, &mut state, move |_admin, id, _max| {
            let dispatch_store = dispatch_store.clone();
            let new_status = new_status.clone();
            async move {
                sqlx::query("UPDATE firmware_rollouts SET status=? WHERE id=?")
                    .bind(new_status)
                    .bind(id)
                    .execute(&dispatch_store.database)
                    .await
                    .unwrap();
                Ok(())
            }
        })
        .await;
    }

    async fn status(store: &Store, id: i64) -> (String, Option<String>) {
        sqlx::query_as("SELECT status, held_reason FROM firmware_rollouts WHERE id=?")
            .bind(id)
            .fetch_one(&store.database)
            .await
            .unwrap()
    }

    #[tokio::test]
    async fn skips_before_window_start() {
        let fx = fixture(1, true).await;
        // 02:59 CST local is one minute before the window opens.
        let calls = run_recorded(&fx.store, at("2026-12-15T08:59:00Z")).await;
        assert_eq!(calls, Vec::new());
        assert_eq!(status(&fx.store, fx.rollout_id).await.0, "queued");
    }

    #[tokio::test]
    async fn skips_unarmed_rollout_inside_window() {
        let fx = fixture(1, false).await;
        let calls = run_recorded(&fx.store, at(START_UTC_MS)).await;
        assert_eq!(calls, Vec::new());
        assert_eq!(status(&fx.store, fx.rollout_id).await.0, "queued");
    }

    #[tokio::test]
    async fn skips_running_rollout_with_config_grant_bound_to_same_id() {
        let f = fixture(1, true).await;
        sqlx::query("UPDATE firmware_rollouts SET status='running' WHERE id=?")
            .bind(f.rollout_id)
            .execute(&f.store.database)
            .await
            .unwrap();
        let grant_id: i64 =
            sqlx::query_scalar("UPDATE armed_grants SET consumed_at=unixepoch() RETURNING id")
                .fetch_one(&f.store.database)
                .await
                .unwrap();
        sqlx::query(
            "INSERT INTO armed_grant_dispatch_bindings (grant_id, job_id, job_kind) VALUES (?, ?, ?)",
        )
        .bind(grant_id)
        .bind(f.rollout_id)
        .bind(crate::arming::DispatchJobKind::ConfigJob.as_str())
        .execute(&f.store.database)
        .await
        .unwrap();

        assert_eq!(run_recorded(&f.store, at(START_UTC_MS)).await, Vec::new());
    }

    #[tokio::test]
    async fn skips_when_global_stop_is_engaged() {
        let fx = fixture(1, true).await;
        sqlx::query(
            "UPDATE config_stop SET actor='window-admin', reason='halt', \
             stopped_at=unixepoch() WHERE singleton=1",
        )
        .execute(&fx.store.database)
        .await
        .unwrap();
        let calls = run_recorded(&fx.store, at(START_UTC_MS)).await;
        assert_eq!(calls, Vec::new());
        assert_eq!(status(&fx.store, fx.rollout_id).await.0, "queued");
    }

    #[tokio::test]
    async fn skips_for_demoted_disabled_admin_or_revoked_key() {
        let fx = fixture(1, true).await;
        sqlx::query("UPDATE users SET role='operator' WHERE id=?")
            .bind(fx.user_id)
            .execute(&fx.store.database)
            .await
            .unwrap();
        assert_eq!(run_recorded(&fx.store, at(START_UTC_MS)).await, Vec::new());
        sqlx::query("UPDATE users SET role='admin', enabled=0 WHERE id=?")
            .bind(fx.user_id)
            .execute(&fx.store.database)
            .await
            .unwrap();
        assert_eq!(run_recorded(&fx.store, at(START_UTC_MS)).await, Vec::new());
        sqlx::query("UPDATE users SET enabled=1 WHERE id=?")
            .bind(fx.user_id)
            .execute(&fx.store.database)
            .await
            .unwrap();
        sqlx::query("UPDATE hardware_keys SET revoked_at=unixepoch() WHERE id=?")
            .bind(fx.key_id)
            .execute(&fx.store.database)
            .await
            .unwrap();
        assert_eq!(run_recorded(&fx.store, at(START_UTC_MS)).await, Vec::new());
        assert_eq!(status(&fx.store, fx.rollout_id).await.0, "queued");
    }

    #[tokio::test]
    async fn holds_rollout_at_cutoff_without_dispatch() {
        let fx = fixture(1, true).await;
        // 03:45 CST local: the window cutoff is reached.
        let calls = run_recorded(&fx.store, at(CUTOFF_UTC_MS)).await;
        assert_eq!(calls, Vec::new());
        let (state, reason) = status(&fx.store, fx.rollout_id).await;
        assert_eq!(state, "held");
        assert_eq!(reason.as_deref(), Some("cutoff"));
    }

    #[tokio::test]
    async fn dispatches_canary_serially_at_window_start() {
        let fx = fixture(1, true).await;
        let calls = run_recorded(&fx.store, at(START_UTC_MS)).await;
        assert_eq!(calls, vec![("window-admin".to_string(), fx.rollout_id, 1)]);
    }

    #[tokio::test]
    async fn setting_increase_keeps_an_armed_legacy_rollout_serial() {
        let fx = fixture(2, true).await;
        let before = run_recorded(&fx.store, at(START_UTC_MS)).await;
        sqlx::raw_sql(
            "INSERT INTO settings VALUES ('firmware_rollout_curve','linear'),
                ('firmware_linear_concurrency','16')",
        )
        .execute(&fx.store.database)
        .await
        .unwrap();
        let calls = run_recorded(&fx.store, at(START_UTC_MS)).await;
        assert_eq!(calls, vec![("window-admin".to_string(), fx.rollout_id, 1)]);
        assert_eq!(before, calls);

        let admin = Admin::for_test();
        let (code, body) = super::super::web::advance_rollout(&fx.store, &admin, fx.rollout_id, 2)
            .await
            .unwrap_err();
        assert_eq!(code, StatusCode::CONFLICT);
        assert_eq!(
            body.0["detail"],
            "Scheduled firmware rollouts run one device at a time."
        );
    }

    #[test]
    fn firmware_worker_enabled_defaults_to_false() {
        assert!(!crate::config::Config::default().firmware_worker_enabled);
    }

    #[tokio::test]
    async fn completing_rollout_records_completion_audit_alert() {
        let fx = fixture(1, true).await;
        run_with_resulting_status(&fx.store, at(START_UTC_MS), "complete").await;
        assert_eq!(
            audit_actions(&fx.store, fx.rollout_id).await,
            vec!["firmware.worker.rollout_completed".to_string()]
        );
    }

    #[tokio::test]
    async fn held_rollout_records_alert_audit_alert() {
        let fx = fixture(1, true).await;
        run_with_resulting_status(&fx.store, at(START_UTC_MS), "held").await;
        assert_eq!(
            audit_actions(&fx.store, fx.rollout_id).await,
            vec!["firmware.worker.alert".to_string()]
        );
    }

    #[tokio::test]
    async fn third_consecutive_failure_records_alert_audit_alert() {
        let fx = fixture(1, true).await;
        let mut state = WorkerState::default();
        for _ in 0..FAILURE_ALERT_THRESHOLD {
            run_once_with(
                &fx.store,
                at(START_UTC_MS),
                &mut state,
                |_admin, _id, _max| async {
                    Err((
                        StatusCode::INTERNAL_SERVER_ERROR,
                        Json(serde_json::json!({"detail": "boom"})),
                    ))
                },
            )
            .await;
        }
        assert_eq!(state.consecutive_failures, FAILURE_ALERT_THRESHOLD);
        assert_eq!(
            audit_actions(&fx.store, fx.rollout_id).await,
            vec!["firmware.worker.alert".to_string()]
        );
    }

    #[tokio::test]
    async fn sustained_unavailable_weather_alerts_once_until_a_reading_returns() {
        let fx = fixture(1, true).await;
        let mut state = WorkerState::default();
        let admin = Admin::for_test();
        for reason in [
            crate::weather::UNAVAILABLE,
            "Weather Guard holds firmware updates below the minimum temperature.",
            crate::weather::UNAVAILABLE,
            crate::weather::UNAVAILABLE,
        ] {
            handle_dispatch_result(
                &fx.store,
                &mut state,
                &admin,
                fx.rollout_id,
                Err(crate::weather::hold_response(reason)),
            )
            .await;
        }
        assert_eq!(
            audit_actions(&fx.store, fx.rollout_id).await,
            Vec::<String>::new()
        );

        for _ in 0..2 {
            handle_dispatch_result(
                &fx.store,
                &mut state,
                &admin,
                fx.rollout_id,
                Err(crate::weather::hold_response(crate::weather::UNAVAILABLE)),
            )
            .await;
        }
        assert_eq!(
            audit_actions(&fx.store, fx.rollout_id).await,
            ["firmware.worker.weather_unavailable"]
        );
    }

    #[tokio::test]
    async fn spawn_disabled_returns_none_and_stop_shuts_down() {
        let fx = fixture(1, true).await;
        let (_disabled_tx, disabled_rx) = watch::channel(false);
        assert!(spawn(false, fx.store.clone(), disabled_rx).is_none());
        let (stop_tx, stop_rx) = watch::channel(false);
        let handle = spawn(true, fx.store, stop_rx).unwrap();
        stop_tx.send_replace(true);
        tokio::time::timeout(Duration::from_secs(5), handle)
            .await
            .expect("worker should stop when the stop sender fires")
            .unwrap();
    }
}
