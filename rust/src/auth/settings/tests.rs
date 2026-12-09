use super::*;
use crate::{auth::password, bootstrap::storage::Database};

type TestResult = Result<(), Box<dyn std::error::Error>>;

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

fn temperature() -> Patch {
    BTreeMap::from([("temperature_unit".into(), "c".into())])
}

#[tokio::test]
async fn settings_reads_require_a_session_and_writes_require_admin() -> TestResult {
    let dir = tempfile::tempdir()?;
    let db = Database::open(&dir.path().join("data/manager.db")).await?;
    let service = SettingsService::new(db.pool().clone());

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
    let dir = tempfile::tempdir()?;
    let db = Database::open(&dir.path().join("data/manager.db")).await?;
    let service = SettingsService::new(db.pool().clone());
    let admin = session(db.pool(), "admin").await?;
    let token = Some(admin.as_str());
    sqlx::query(
        "INSERT INTO settings VALUES ('autoupdate_enabled', 'false'), ('internal', 'keep')",
    )
    .execute(db.pool())
    .await?;

    let mut patch = temperature();
    patch.insert("timezone".into(), "UTC".into());
    service.update(token, Ok(patch.clone())).await?;
    service.update(token, Ok(patch)).await?;
    service
        .update(
            token,
            Ok(BTreeMap::from([("temperature_unit".into(), "f".into())])),
        )
        .await?;
    let audit: Vec<(String, String)> = sqlx::query_as(
        "SELECT actor, request_id FROM audit_events WHERE action = 'settings.changed' ORDER BY id",
    )
    .fetch_all(db.pool())
    .await?;
    assert_eq!(audit.len(), 2);
    assert!(
        audit
            .iter()
            .all(|(actor, id)| actor == "admin" && !id.is_empty())
    );
    assert_ne!(audit[0].1, audit[1].1);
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
    let service = SettingsService::new(db.pool().clone());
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
         WHEN NEW.action = 'settings.changed'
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
