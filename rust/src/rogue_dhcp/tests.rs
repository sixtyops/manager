use std::{net::IpAddr, sync::Mutex};

use sqlx::SqlitePool;

use super::*;

const ROGUE_IP: IpAddr = IpAddr::V4(std::net::Ipv4Addr::new(203, 0, 113, 9));

fn rogue(at: i64) -> Evidence {
    Evidence::Rogue {
        server_ip: ROGUE_IP,
        observed_at_ms: at,
    }
}

async fn fixture() -> (tempfile::TempDir, SqlitePool) {
    let directory = tempfile::tempdir().unwrap();
    let pool = SqlitePool::connect_with(
        sqlx::sqlite::SqliteConnectOptions::new()
            .filename(directory.path().join("manager.db"))
            .create_if_missing(true),
    )
    .await
    .unwrap();
    sqlx::migrate!().run(&pool).await.unwrap();
    sqlx::query("INSERT INTO sites (id, name) VALUES (7, 'Rogue test')")
        .execute(&pool)
        .await
        .unwrap();
    sqlx::query("INSERT INTO secret_versions VALUES ('radio', 1, 'verified', 1, '')")
        .execute(&pool)
        .await
        .unwrap();
    sqlx::query(
        "INSERT INTO devices (id, ip, site_id, vendor, model, role, secret_id, secret_version)
         VALUES (42, '192.0.2.42', 7, 'tachyon', 'TNA-301', 'ap', 'radio', 1)",
    )
    .execute(&pool)
    .await
    .unwrap();
    (directory, pool)
}

async fn alert_count(pool: &SqlitePool, action: &str) -> i64 {
    sqlx::query_scalar("SELECT count(*) FROM audit_events WHERE action = ?1")
        .bind(action)
        .fetch_one(pool)
        .await
        .unwrap()
}

#[derive(Default)]
struct FakeAlertSink(Mutex<Vec<(String, i64)>>);

impl AlertSink for FakeAlertSink {
    fn deliver(&self, alert: Alert<'_>) {
        self.0
            .lock()
            .unwrap()
            .push((alert.action.to_owned(), alert.incident.id));
    }
}

#[test]
fn missing_evidence_never_changes_state() {
    for state in [
        State::Unknown,
        State::Clear,
        State::Detected,
        State::Cleared,
    ] {
        assert_eq!(next_state(state, Evidence::Missing), state);
    }
}

#[test]
fn state_transitions_follow_the_contract() {
    assert_eq!(next_state(State::Unknown, rogue(1)), State::Detected);
    assert_eq!(next_state(State::Clear, rogue(1)), State::Detected);
    assert_eq!(next_state(State::Cleared, rogue(1)), State::Detected);
    assert_eq!(
        next_state(State::Detected, Evidence::Clear { observed_at_ms: 2 }),
        State::Cleared
    );
    assert_eq!(
        next_state(State::Unknown, Evidence::Clear { observed_at_ms: 2 }),
        State::Clear
    );
    assert_eq!(
        next_state(State::Cleared, Evidence::Clear { observed_at_ms: 2 }),
        State::Cleared
    );
}

#[tokio::test]
async fn missing_evidence_stays_unknown_and_writes_nothing() {
    let (_dir, pool) = fixture().await;
    let outcome = observe(&pool, 42, 7, "", Evidence::Missing).await.unwrap();
    assert_eq!(outcome.state, State::Unknown);
    assert_eq!(current_state(&pool, 42).await.unwrap(), State::Unknown);
    let rows: i64 = sqlx::query_scalar("SELECT count(*) FROM rogue_dhcp_incidents")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(rows, 0);
}

#[tokio::test]
async fn rogue_evidence_alerts_once_with_site_and_device() {
    let (_dir, pool) = fixture().await;
    let outcome = observe(&pool, 42, 7, "op-1", rogue(1_000)).await.unwrap();
    assert_eq!(outcome.state, State::Detected);
    assert!(outcome.alert_emitted);
    let incident = outcome.incident.clone().unwrap();
    assert_eq!(incident.device_id, 42);
    assert_eq!(incident.site_id, 7);
    assert_eq!(incident.rogue_server_ip.as_deref(), Some("203.0.113.9"));

    let read_back = read_incident_by_operation_key(&pool, "op-1")
        .await
        .unwrap()
        .unwrap();
    assert_eq!(read_back, incident);
}

#[tokio::test]
async fn repeat_evidence_dedupes_to_one_incident() {
    let (_dir, pool) = fixture().await;
    let sink = FakeAlertSink::default();
    let first = observe_with_sink(&pool, 42, 7, "op-1", rogue(1_000), &sink)
        .await
        .unwrap();
    let retry = observe_with_sink(&pool, 42, 7, "op-1", rogue(1_000), &sink)
        .await
        .unwrap();
    let new_key = observe_with_sink(&pool, 42, 7, "op-2", rogue(2_000), &sink)
        .await
        .unwrap();
    assert!(retry.deduplicated && !retry.alert_emitted);
    assert!(new_key.deduplicated && !new_key.alert_emitted);
    assert_eq!(retry.incident, first.incident);
    let incident_id = first.incident.as_ref().unwrap().id;
    assert_eq!(new_key.incident.unwrap().id, incident_id);
    assert_eq!(sink.0.lock().unwrap().len(), 1);
    assert_eq!(
        sink.0.lock().unwrap()[0],
        (DETECTED_ACTION.to_owned(), incident_id)
    );
    assert_eq!(alert_count(&pool, DETECTED_ACTION).await, 0);
    let rows: i64 = sqlx::query_scalar("SELECT count(*) FROM rogue_dhcp_incidents")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(rows, 1);
    assert_eq!(
        read_incident_by_operation_key(&pool, "op-1")
            .await
            .unwrap()
            .unwrap()
            .evidence_count,
        2
    );
}

#[tokio::test]
async fn confirming_clear_clears_and_missing_does_not() {
    let (_dir, pool) = fixture().await;
    observe(&pool, 42, 7, "op-1", rogue(1_000)).await.unwrap();
    let missing = observe(&pool, 42, 7, "op-x", Evidence::Missing)
        .await
        .unwrap();
    assert_eq!(missing.state, State::Detected);

    let cleared = observe(
        &pool,
        42,
        7,
        "op-clear",
        Evidence::Clear {
            observed_at_ms: 3_000,
        },
    )
    .await
    .unwrap();
    assert_eq!(cleared.state, State::Cleared);
    assert!(cleared.alert_emitted);
    assert_eq!(alert_count(&pool, CLEARED_ACTION).await, 0);

    let again = observe(
        &pool,
        42,
        7,
        "op-clear-2",
        Evidence::Clear {
            observed_at_ms: 4_000,
        },
    )
    .await
    .unwrap();
    assert_eq!(again.state, State::Cleared);
    let retry = observe(&pool, 42, 7, "op-1", rogue(5_000)).await.unwrap();
    assert!(retry.deduplicated);
    assert_eq!(retry.state, State::Cleared);
    assert_eq!(alert_count(&pool, DETECTED_ACTION).await, 0);
}

#[tokio::test]
async fn clear_without_detection_records_clear_without_alert() {
    let (_dir, pool) = fixture().await;
    let outcome = observe(
        &pool,
        42,
        7,
        "op-clear",
        Evidence::Clear {
            observed_at_ms: 1_000,
        },
    )
    .await
    .unwrap();
    assert_eq!(outcome.state, State::Clear);
    assert!(!outcome.alert_emitted);
    assert_eq!(alert_count(&pool, DETECTED_ACTION).await, 0);
    assert_eq!(current_state(&pool, 42).await.unwrap(), State::Clear);
}

#[tokio::test]
async fn detection_sends_no_device_write() {
    let (_dir, pool) = fixture().await;
    observe(&pool, 42, 7, "op-1", rogue(1_000)).await.unwrap();
    observe(
        &pool,
        42,
        7,
        "op-clear",
        Evidence::Clear {
            observed_at_ms: 2_000,
        },
    )
    .await
    .unwrap();
    let jobs: i64 = sqlx::query_scalar("SELECT count(*) FROM queue_jobs")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(jobs, 0);
    let writes: i64 =
        sqlx::query_scalar("SELECT count(*) FROM audit_events WHERE action = 'write'")
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(writes, 0);
}

#[tokio::test]
async fn unknown_device_or_site_is_rejected_without_rows() {
    let (_dir, pool) = fixture().await;
    assert!(matches!(
        observe(&pool, 999, 7, "op-1", rogue(1_000)).await,
        Err(Error::UnknownDeviceOrSite)
    ));
    assert!(matches!(
        observe(&pool, 42, 999, "op-1", rogue(1_000)).await,
        Err(Error::UnknownDeviceOrSite)
    ));
    assert!(matches!(
        observe(&pool, 42, 7, "", rogue(1_000)).await,
        Err(Error::Input)
    ));
    assert_eq!(alert_count(&pool, DETECTED_ACTION).await, 0);
}

#[tokio::test]
async fn device_on_another_site_records_no_incident_or_alert() {
    let (_dir, pool) = fixture().await;
    sqlx::query("INSERT INTO sites (id, name) VALUES (8, 'Other site')")
        .execute(&pool)
        .await
        .unwrap();
    let sink = FakeAlertSink::default();

    assert!(matches!(
        observe_with_sink(&pool, 42, 8, "op-wrong-site", rogue(1_000), &sink).await,
        Err(Error::UnknownDeviceOrSite)
    ));
    let incidents: i64 = sqlx::query_scalar("SELECT count(*) FROM rogue_dhcp_incidents")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(incidents, 0);
    assert!(sink.0.lock().unwrap().is_empty());
}
