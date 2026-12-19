use std::{
    env,
    fs::{self, File},
    process::Command,
};

use tracing::instrument::WithSubscriber;

use super::*;
use crate::{auth::password, bootstrap::storage::Database};

type TestResult = Result<(), Box<dyn std::error::Error>>;

#[test]
fn poller_concurrency_accepts_only_values_in_range() {
    for value in ["4", "48", "128"] {
        assert!(normalize("poller_concurrency", &Value::from(value)).is_ok());
    }
    for value in ["3", "129", "x"] {
        assert!(matches!(
            normalize("poller_concurrency", &Value::from(value)),
            Err(AuthError::Input)
        ));
    }
}

async fn session(db: &SqlitePool, role: &str) -> Result<String, AuthError> {
    let token = password::random_id()?;
    let id: i64 = sqlx::query_scalar(
        "INSERT INTO users (username, password_hash, role) VALUES (?, '', ?) RETURNING id",
    )
    .bind(role)
    .bind(role)
    .fetch_one(db)
    .await?;
    sqlx::query("INSERT INTO sessions VALUES (?, ?, unixepoch() + 600, NULL)")
        .bind(password::digest(&token).as_slice())
        .bind(id)
        .execute(db)
        .await?;
    Ok(token)
}

#[tokio::test]
async fn linear_concurrency_settings_default_and_reject_malformed_updates() -> TestResult {
    let dir = tempfile::tempdir()?;
    let db = Database::open(&dir.path().join("data/manager.db")).await?;
    let admin = session(db.pool(), "admin").await?;
    let token = Some(admin.as_str());
    let service = SettingsService::new(
        db.pool().clone(),
        Url::parse("https://manager.example")?,
        false,
    );
    assert_eq!(
        service.read(token).await?.settings[LINEAR_CONCURRENCY_KEY],
        "1"
    );
    let patch = |value| Ok(BTreeMap::from([(LINEAR_CONCURRENCY_KEY.into(), value)]));
    for value in 1..=16 {
        service
            .update(token, patch(value.to_string().into()))
            .await?;
    }
    for invalid in [
        "0".into(),
        "17".into(),
        "".into(),
        " 4".into(),
        "+4".into(),
        "04".into(),
        "4.0".into(),
        "x".into(),
        4.into(),
        true.into(),
        Value::Null,
    ] {
        assert!(matches!(
            service.update(token, patch(invalid)).await,
            Err(AuthError::Input)
        ));
    }
    let settings = service.read(token).await?.settings;
    assert_eq!(settings[LINEAR_CONCURRENCY_KEY], "16");
    assert_eq!(settings["poller_concurrency"], "48");
    Ok(())
}

fn temperature() -> Patch {
    BTreeMap::from([("temperature_unit".into(), "c".into())])
}

#[test]
fn settings_accept_both_slack_hosts_and_empty_values() {
    for value in [
        "",
        "https://hooks.slack.com/services/test",
        "https://hooks.slack-gov.com/services/test",
    ] {
        assert!(normalize(SLACK_WEBHOOK, &Value::from(value)).is_ok_and(|text| text == value));
    }
    for value in [
        "https://example.invalid/services/test",
        "http://hooks.slack.com/services/test",
        "https://hooks.slack.com:8443/services/test",
        "https://user@hooks.slack.com/services/test",
        "https://hooks.slack.com/test",
    ] {
        assert!(matches!(
            normalize(SLACK_WEBHOOK, &Value::from(value)),
            Err(AuthError::Input)
        ));
    }
}

#[tokio::test]
async fn settings_reads_require_a_session_and_writes_require_admin() -> TestResult {
    let dir = tempfile::tempdir()?;
    let db = Database::open(&dir.path().join("data/manager.db")).await?;
    let service = SettingsService::new(
        db.pool().clone(),
        Url::parse("https://manager.example")?,
        false,
    );

    assert!(matches!(
        service.read(None).await,
        Err(AuthError::Unauthenticated)
    ));
    assert!(matches!(
        service.update(None, Ok(temperature())).await,
        Err(AuthError::Unauthenticated)
    ));
    for role in ["operator", "viewer"] {
        let token = session(db.pool(), role).await?;
        assert!(service.read(Some(&token)).await.is_ok());
        assert!(matches!(
            service.update(Some(&token), Ok(temperature())).await,
            Err(AuthError::Forbidden)
        ));
    }
    assert!(
        sqlx::query("SELECT key FROM settings")
            .fetch_optional(db.pool())
            .await?
            .is_none()
    );
    Ok(())
}

#[tokio::test]
async fn settings_patch_preserves_other_rows_and_audits_each_change_once() -> TestResult {
    const TRACE_CHILD: &str = "MANAGER_TEST_SETTINGS_AUDIT_TRACE_CHILD";
    if env::var_os(TRACE_CHILD).is_none() {
        // Other settings tests can register the trace callsite without a subscriber.
        let child = Command::new(env::current_exe()?)
            .args([
                "--exact",
                "auth::settings::tests::settings_patch_preserves_other_rows_and_audits_each_change_once",
            ])
            .env(TRACE_CHILD, "1")
            .output()?;
        let stdout = String::from_utf8_lossy(&child.stdout);
        assert!(
            child.status.success(),
            "{stdout}\n{}",
            String::from_utf8_lossy(&child.stderr)
        );
        assert!(stdout.contains("1 passed"), "{stdout}");
        return Ok(());
    }

    let dir = tempfile::tempdir()?;
    let db = Database::open(&dir.path().join("data/manager.db")).await?;
    let service = SettingsService::new(
        db.pool().clone(),
        Url::parse("https://manager.example")?,
        false,
    );
    let admin = session(db.pool(), "admin").await?;
    let token = Some(admin.as_str());
    sqlx::query(
        "INSERT INTO settings VALUES ('autoupdate_enabled', 'false'), ('internal', 'keep')",
    )
    .execute(db.pool())
    .await?;

    let mut patch = temperature();
    patch.insert("timezone".into(), "UTC".into());
    let marker = "synthetic-webhook-marker-1135";
    patch.insert(
        SLACK_WEBHOOK.into(),
        format!("https://hooks.slack.com/services/TEST/TEST/{marker}").into(),
    );
    let trace_path = dir.path().join("trace.log");
    let subscriber = tracing_subscriber::fmt()
        .with_ansi(false)
        .with_writer(File::create(&trace_path)?)
        .finish();
    service
        .update(token, Ok(patch.clone()))
        .with_subscriber(subscriber)
        .await?;
    service.update(token, Ok(patch)).await?;
    service
        .update(
            token,
            Ok(BTreeMap::from([("temperature_unit".into(), "f".into())])),
        )
        .await?;
    let audit: Vec<(String, String, String, String)> = sqlx::query_as(
        "SELECT actor, request_id, target, detail_json FROM audit_events
         WHERE action = 'settings.update' ORDER BY id",
    )
    .fetch_all(db.pool())
    .await?;
    assert_eq!(audit.len(), 2);
    assert!(
        audit.iter().all(|(actor, id, target, _)| actor == "admin"
            && !id.is_empty()
            && target == "settings")
    );
    assert_ne!(audit[0].1, audit[1].1);
    assert!(!format!("{audit:?}").contains(marker));
    let trace = fs::read_to_string(trace_path)?;
    assert!(!trace.contains(marker));
    assert!(
        trace
            .lines()
            .any(|line| line.contains("settings.changed") && line.contains(&audit[0].1))
    );
    let settings = service.read(token).await?;
    assert_eq!(
        settings.settings.get("timezone").map(String::as_str),
        Some("UTC")
    );
    assert_eq!(
        settings
            .settings
            .get("autoupdate_enabled")
            .map(String::as_str),
        Some("false")
    );
    assert!(!settings.settings.contains_key("internal"));
    let internal: String = sqlx::query_scalar("SELECT value FROM settings WHERE key = 'internal'")
        .fetch_one(db.pool())
        .await?;
    assert_eq!(internal, "keep");
    Ok(())
}

#[tokio::test]
async fn invalid_patch_and_audit_failure_leave_settings_unchanged() -> TestResult {
    let dir = tempfile::tempdir()?;
    let db = Database::open(&dir.path().join("data/manager.db")).await?;
    let admin = session(db.pool(), "admin").await?;
    let token = Some(admin.as_str());
    let service = SettingsService::new(
        db.pool().clone(),
        Url::parse("https://manager.example")?,
        false,
    );
    let mut patch = temperature();
    patch.insert("timezone".into(), "../invalid".into());
    assert!(matches!(
        service.update(token, Ok(patch)).await,
        Err(AuthError::Input)
    ));
    assert!(
        !service
            .read(token)
            .await?
            .settings
            .contains_key("temperature_unit")
    );

    sqlx::query(
        "CREATE TRIGGER reject_settings_audit BEFORE INSERT ON audit_events
         WHEN NEW.action = 'settings.update'
         BEGIN SELECT RAISE(ABORT, 'audit test failure'); END",
    )
    .execute(db.pool())
    .await?;
    assert!(matches!(
        service.update(token, Ok(temperature())).await,
        Err(AuthError::Storage(_))
    ));
    assert!(
        !service
            .read(token)
            .await?
            .settings
            .contains_key("temperature_unit")
    );
    Ok(())
}
