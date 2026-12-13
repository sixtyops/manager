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

#[derive(sqlx::FromRow)]
struct Candidate {
    id: i64,
    status: String,
    plan_digest: String,
    window_key: String,
    start_utc_ms: Option<i64>,
    cutoff_utc_ms: i64,
    ramp_ordinal: i64,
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
    loop {
        if *stop.borrow() {
            return;
        }
        tokio::select! {
            biased;
            _ = stop.changed() => return,
            _ = tick.tick() => {
                run_once(&store, Timestamp::now().as_millisecond()).await;
            }
        }
    }
}

/// One worker tick at `now_utc_ms`, dispatching through the shared executor.
pub(crate) async fn run_once(store: &Store, now_utc_ms: i64) {
    let dispatch_store = store.clone();
    run_once_with(store, now_utc_ms, |admin, id, max_concurrent| {
        let dispatch_store = dispatch_store.clone();
        async move {
            super::web::advance_rollout(&dispatch_store, &admin, id, max_concurrent).await
        }
    })
    .await;
}

async fn run_once_with<F, Fut>(store: &Store, now_utc_ms: i64, mut step: F)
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
        "SELECT id, status, plan_digest, window_key, start_utc_ms, cutoff_utc_ms, ramp_ordinal \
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
        let max_concurrent = if candidate.ramp_ordinal <= 1 {
            1
        } else {
            super::batch::MAX_WAVE_CONCURRENCY
        };
        if let Err(error) = step(admin, candidate.id, max_concurrent).await {
            tracing::warn!(
                rollout_id = candidate.id,
                status = error.0.as_u16(),
                "firmware_rollout_worker.step_failed"
            );
        }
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
        run_once_with(store, now_utc_ms, move |admin, id, max_concurrent| {
            let recorded = Arc::clone(&recorded);
            async move {
                recorded
                    .lock()
                    .unwrap()
                    .push((admin.username().to_owned(), id, max_concurrent));
                Ok(())
            }
        })
        .await;
        calls.lock().unwrap().clone()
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
    async fn dispatches_post_soak_wave_at_window_start() {
        let fx = fixture(2, true).await;
        let calls = run_recorded(&fx.store, at(START_UTC_MS)).await;
        assert_eq!(
            calls,
            vec![(
                "window-admin".to_string(),
                fx.rollout_id,
                super::super::batch::MAX_WAVE_CONCURRENCY
            )]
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
