use axum::{Router, http::StatusCode, routing::post};
use tokio::{sync::mpsc, task::JoinHandle};
use tracing::instrument::WithSubscriber;

use super::*;

const MARKER: &str = "synthetic-backup-webhook-token";
const APPROVED_AT: i64 = 100_000;
const STALE_AT: i64 = APPROVED_AT + 36 * 60 * 60 * 1_000;

struct Receiver {
    url: Zeroizing<String>,
    messages: mpsc::UnboundedReceiver<String>,
    task: JoinHandle<()>,
}

impl Receiver {
    async fn open(status: StatusCode) -> Self {
        Self::open_with_response(move || async move { status }).await
    }

    async fn open_with_response<F, Fut>(response: F) -> Self
    where
        F: FnOnce() -> Fut + Clone + Send + Sync + 'static,
        Fut: Future<Output = StatusCode> + Send,
    {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = Zeroizing::new(format!(
            "http://{}/services/{MARKER}",
            listener.local_addr().unwrap()
        ));
        let (tx, messages) = mpsc::unbounded_channel();
        let app = Router::new().route(
            "/services/{token}",
            post(move |body: String| async move {
                if tx.send(body).is_err() {
                    return StatusCode::GONE;
                }
                response().await
            }),
        );
        let task = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        Self {
            url,
            messages,
            task,
        }
    }

    async fn configure(&self, pool: &sqlx::SqlitePool) {
        set_webhook(pool, &self.url).await;
    }

    fn expect_one(&mut self, reason: &str) {
        let body = self.messages.try_recv().expect("Expected a Slack request");
        let payload: Value = serde_json::from_str(&body).unwrap();
        assert!(payload["text"].as_str().unwrap().contains(reason));
        self.expect_none();
    }

    fn expect_none(&mut self) {
        assert!(matches!(
            self.messages.try_recv(),
            Err(mpsc::error::TryRecvError::Empty)
        ));
    }
}

async fn set_webhook(pool: &sqlx::SqlitePool, value: &str) {
    sqlx::query(
        "INSERT INTO settings VALUES ('slack_webhook_url', ?)
         ON CONFLICT(key) DO UPDATE SET value = excluded.value",
    )
    .bind(value)
    .execute(pool)
    .await
    .unwrap();
}

impl Drop for Receiver {
    fn drop(&mut self) {
        self.task.abort();
    }
}

async fn scan(backups: &Backups, now: i64) {
    backups
        .report_backup_alerts(&RwLock::new(()), now)
        .await
        .unwrap();
}

async fn capture_traces<T>(path: &std::path::Path, run: impl Future<Output = T>) -> T {
    // Keep callsite interest per subscriber when parallel tests log outside this capture.
    let _fallback = tracing::Dispatch::new(tracing::subscriber::NoSubscriber::default());
    let subscriber = tracing_subscriber::fmt()
        .with_ansi(false)
        .with_max_level(tracing::Level::TRACE)
        .with_writer(std::fs::File::create(path).unwrap())
        .finish();
    run.with_subscriber(subscriber).await
}

async fn audit_actions(pool: &sqlx::SqlitePool) -> Vec<String> {
    let entries: Vec<(String, String)> = sqlx::query_as(
        "SELECT action, detail_json FROM audit_events
         WHERE action IN ('backup.stale', 'backup.repeated_failure') ORDER BY id",
    )
    .fetch_all(pool)
    .await
    .unwrap();
    assert!(entries.iter().all(|(_, detail)| !detail.contains(MARKER)));
    entries.into_iter().map(|(action, _)| action).collect()
}

async fn approve_at(pool: &sqlx::SqlitePool) {
    sqlx::query("UPDATE devices SET pin_approved_at = ? WHERE id = 1")
        .bind(APPROVED_AT / 1_000)
        .execute(pool)
        .await
        .unwrap();
}

async fn save(backups: &Backups, at: i64) {
    let mut tx = backups
        .store
        .database
        .begin_with("BEGIN IMMEDIATE")
        .await
        .unwrap();
    backups
        .store
        .save_config_snapshot(&mut tx, 1, at, sample_export())
        .await
        .unwrap();
    tx.commit().await.unwrap();
}

#[tokio::test]
async fn stale_backup_alerts_once_until_a_successful_backup() {
    let (_directory, pool, backups) = fixture().await;
    approve_at(&pool).await;
    let mut receiver = Receiver::open(StatusCode::OK).await;
    receiver.configure(&pool).await;

    scan(&backups, STALE_AT).await;
    receiver.expect_none();
    tokio::join!(scan(&backups, STALE_AT + 1), scan(&backups, STALE_AT + 1));
    receiver.expect_one("36 hours");
    let restarted = Backups::new(backups.store.clone(), Arc::clone(&backups.queue), || {
        clock().utc_ms
    });
    scan(&restarted, STALE_AT + 2).await;
    receiver.expect_none();
    assert_eq!(audit_actions(&pool).await, ["backup.stale"]);

    let recovered_at = STALE_AT + 3;
    save(&restarted, recovered_at).await;
    scan(&restarted, recovered_at + 1).await;
    receiver.expect_none();
    scan(&restarted, recovered_at + STALE_AT - APPROVED_AT + 1).await;
    receiver.expect_one("36 hours");
    assert_eq!(audit_actions(&pool).await, ["backup.stale", "backup.stale"]);
}

#[tokio::test]
async fn stale_backup_logs_and_audits_without_a_webhook() {
    let (directory, pool, backups) = fixture().await;
    approve_at(&pool).await;
    let mut receiver = Receiver::open(StatusCode::OK).await;
    let trace_path = directory.path().join("stale.log");
    capture_traces(&trace_path, scan(&backups, STALE_AT + 1)).await;
    assert!(
        std::fs::read_to_string(trace_path)
            .unwrap()
            .lines()
            .any(|line| line.ends_with("backup.stale device_id=1"))
    );
    assert_eq!(audit_actions(&pool).await, ["backup.stale"]);

    receiver.expect_none();
    receiver.configure(&pool).await;
    scan(&backups, STALE_AT + 2).await;
    receiver.expect_none();
    assert_eq!(audit_actions(&pool).await, ["backup.stale"]);
}

async fn fail_backup(backups: &Backups, attempt: u32) {
    let now = backups.clock();
    let request = LeaseRequest::new("alert-test", now, now.utc_ms + LEASE_MS).unwrap();
    let key = format!("backup:1:1:failed-{attempt}");
    let lease = backups
        .claim(1, "1", &key, &request)
        .await
        .unwrap()
        .unwrap();
    let ip = "127.0.0.1".parse().unwrap();
    let device = target(&mut backups.store.database.acquire().await.unwrap(), ip)
        .await
        .unwrap()
        .unwrap();
    backups
        .finish(
            &lease,
            ip,
            &device,
            "operator",
            &key,
            Err(BackupFailure::ReadFailed),
        )
        .await
        .unwrap();
    backups.queue.forget_backup(&lease).await;
}

#[tokio::test]
async fn repeated_failures_share_one_incident_with_overdue_backups() {
    let (_directory, pool, backups) = fixture().await;
    let mut receiver = Receiver::open(StatusCode::OK).await;
    receiver.configure(&pool).await;
    save(&backups, APPROVED_AT).await;
    fail_backup(&backups, 1).await;
    scan(&backups, STALE_AT).await;
    receiver.expect_none();

    fail_backup(&backups, 2).await;
    scan(&backups, STALE_AT).await;
    receiver.expect_one("2 consecutive");
    fail_backup(&backups, 3).await;
    scan(&backups, STALE_AT + 1).await;
    receiver.expect_none();
    assert_eq!(audit_actions(&pool).await, ["backup.repeated_failure"]);

    save(&backups, STALE_AT + 2).await;
    fail_backup(&backups, 4).await;
    scan(&backups, STALE_AT + 3).await;
    receiver.expect_none();
    fail_backup(&backups, 5).await;
    scan(&backups, STALE_AT + 4).await;
    receiver.expect_one("2 consecutive");
    assert_eq!(audit_actions(&pool).await, ["backup.repeated_failure"; 2]);
}

async fn seed_second_stale_device(pool: &sqlx::SqlitePool, backups: &Backups) {
    let version = backups
        .store
        .stage_secret("second-radio", b"{}")
        .await
        .unwrap();
    sqlx::query(
        "INSERT INTO devices (id, ip, site_id, vendor, model, role, secret_id, secret_version)
         VALUES (2, '127.0.0.2', 1, 'tachyon', 'TNA-301', 'ap', 'second-radio', ?)",
    )
    .bind(version)
    .execute(pool)
    .await
    .unwrap();
    sqlx::query("INSERT INTO config_backup_status VALUES (2, 0)")
        .execute(pool)
        .await
        .unwrap();
}

async fn change_webhook_during_scan(replace: bool) {
    let (_directory, pool, backups) = fixture().await;
    approve_at(&pool).await;
    seed_second_stale_device(&pool, &backups).await;
    let (resume, paused) = watch::channel(false);
    let mut first = Receiver::open_with_response(move || async move {
        let mut paused = paused;
        paused.wait_for(|released| *released).await.unwrap();
        StatusCode::OK
    })
    .await;
    let mut second = Receiver::open(StatusCode::OK).await;
    first.configure(&pool).await;

    let change = async {
        let request = first
            .messages
            .recv()
            .await
            .expect("Expected the first alert");
        assert!(request.contains("Tachyon device 1."));
        if replace {
            second.configure(&pool).await;
        } else {
            set_webhook(&pool, "").await;
        }
        resume.send(true).unwrap();
    };
    tokio::time::timeout(Duration::from_secs(8), async {
        tokio::join!(scan(&backups, STALE_AT + 1), change);
    })
    .await
    .unwrap();

    first.expect_none();
    if replace {
        second.expect_one("Tachyon device 2.");
    } else {
        second.expect_none();
    }
    assert_eq!(audit_actions(&pool).await, ["backup.stale"; 2]);
}

#[tokio::test]
async fn scan_skips_slack_when_the_webhook_is_cleared_between_claims() {
    change_webhook_during_scan(false).await;
}

#[tokio::test]
async fn scan_uses_the_replacement_webhook_for_the_next_claim() {
    change_webhook_during_scan(true).await;
}

#[tokio::test]
async fn slack_send_failure_keeps_the_schedule_running_and_redacts_webhook() {
    let (directory, pool, mut backups) = fixture().await;
    let now = STALE_AT + 2;
    backups.utc_ms = Arc::new(move || now);
    backups.alert_scan_interval = Duration::from_millis(20);
    approve_at(&pool).await;
    save(&backups, now).await;
    seed_second_stale_device(&pool, &backups).await;
    let mut receiver = Receiver::open(StatusCode::SERVICE_UNAVAILABLE).await;
    receiver.configure(&pool).await;
    let trace_path = directory.path().join("failure.log");
    let gate = Arc::new(RwLock::new(()));
    let key = format!(
        "backup:1:0:daily-{}",
        now.div_euclid(crate::queue::backup::DAILY_INTERVAL_MS)
    );
    let observe = async {
        let result = tokio::time::timeout(Duration::from_secs(8), async {
            let body = receiver
                .messages
                .recv()
                .await
                .expect("Expected a Slack request");
            assert!(body.contains("Tachyon device 2."));
            while !std::fs::read_to_string(&trace_path)
                .unwrap()
                .contains("backup.slack_send_failed")
            {
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
            sqlx::query("UPDATE config_backup_status SET last_success_at = ? WHERE device_id = 1")
                .bind(now - crate::queue::backup::DAILY_INTERVAL_MS)
                .execute(&pool)
                .await
                .unwrap();
            loop {
                if let BackupStatus::Finished(result) = backups.status(&key).await.unwrap() {
                    return serde_json::from_str::<BackupOutcome>(&result).unwrap();
                }
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        })
        .await;
        backups.stop_admission(Instant::now());
        result
    };
    let ((), outcome) = tokio::join!(
        capture_traces(&trace_path, backups.run_schedule(gate)),
        observe
    );
    backups.drain().await;
    assert!(matches!(
        outcome.unwrap(),
        BackupOutcome::Failed {
            code: BackupFailure::ReadFailed
        }
    ));
    receiver.expect_none();
    assert_eq!(audit_actions(&pool).await, ["backup.stale"]);
    let log = std::fs::read_to_string(trace_path).unwrap();
    assert_eq!(log.matches("backup.slack_send_failed").count(), 1);
    assert!(!log.contains(MARKER));
    assert!(!log.contains(receiver.url.as_str()));
}

#[tokio::test]
async fn router_with_stale_backup_history_creates_no_alert_while_ap_still_alerts() {
    let (_directory, pool, backups) = fixture().await;
    approve_at(&pool).await;
    for (id, ip, vendor, model, secret_id) in [
        (2_i64, "127.0.0.2", "tachyon", "TNA-301", "tachyon-router"),
        (3_i64, "127.0.0.3", "mikrotik", "CHR", "mikrotik-router"),
    ] {
        let version = backups.store.stage_secret(secret_id, b"{}").await.unwrap();
        sqlx::query(
            "INSERT INTO devices (id, ip, site_id, vendor, model, role, secret_id, secret_version)
             VALUES (?, ?, 1, ?, ?, 'router', ?, ?)",
        )
        .bind(id)
        .bind(ip)
        .bind(vendor)
        .bind(model)
        .bind(secret_id)
        .bind(version)
        .execute(&pool)
        .await
        .unwrap();
        sqlx::query("INSERT INTO config_backup_status VALUES (?, 0)")
            .bind(id)
            .execute(&pool)
            .await
            .unwrap();
        sqlx::query(
            "INSERT INTO config_backup_alerts (device_id, failures, alerted) VALUES (?, 2, 0)",
        )
        .bind(id)
        .execute(&pool)
        .await
        .unwrap();
    }

    let mut receiver = Receiver::open(StatusCode::OK).await;
    receiver.configure(&pool).await;

    scan(&backups, STALE_AT + 1).await;

    receiver.expect_one("Tachyon device 1.");
    assert_eq!(audit_actions(&pool).await, ["backup.stale"]);
    let targets: Vec<String> = sqlx::query_scalar(
        "SELECT target FROM audit_events
         WHERE action IN ('backup.stale', 'backup.repeated_failure') ORDER BY id",
    )
    .fetch_all(&pool)
    .await
    .unwrap();
    assert_eq!(targets, ["1"]);
    let alerted_routers: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM config_backup_alerts
         WHERE device_id IN (2, 3) AND alerted != 0",
    )
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(alerted_routers, 0);
}
