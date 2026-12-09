use super::*;
use crate::bootstrap::storage::Database;

type TestResult = Result<(), Box<dyn std::error::Error>>;

#[tokio::test]
async fn rejected_sign_in_reports_refused() -> TestResult {
    let dir = tempfile::tempdir()?;
    let db = Database::open(&dir.path().join("data/manager.db")).await?;
    sqlx::query(
        "INSERT INTO audit_events (request_id, action, target)
         VALUES ('request-1', 'session.rejected', 'synthetic-target')",
    )
    .execute(db.pool())
    .await?;

    let Json(response) = page(
        db.pool(),
        Page {
            limit: None,
            offset: None,
            action: Some("session.rejected".into()),
            username: None,
        },
        "items",
    )
    .await?;

    assert_eq!(response["items"][0]["result"], "refused");
    Ok(())
}

#[tokio::test]
async fn audit_page_exposes_only_approved_fields() -> TestResult {
    let dir = tempfile::tempdir()?;
    let db = Database::open(&dir.path().join("data/manager.db")).await?;
    sqlx::query(
        "INSERT INTO audit_events (id, at, actor, request_id, action, target, detail_json)
         VALUES (1, 100, 'admin', 'synthetic-request', 'stop.set', 'synthetic-target', ?),
                (2, 200, 'admin', 'synthetic-request', 'stop.set', NULL, 'invalid JSON'),
                (3, 300, 'other', 'synthetic-request', 'stop.set', NULL, '{}')",
    )
    .bind(r#"{"reason":"synthetic-reason","token":"synthetic-token","result":"unapproved"}"#)
    .execute(db.pool())
    .await?;

    let Json(response) = page(
        db.pool(),
        Page {
            limit: Some(1),
            offset: Some(1),
            action: Some("stop.set".into()),
            username: Some("ADMIN".into()),
        },
        "entries",
    )
    .await?;

    assert_eq!(
        response,
        json!({
            "total": 2,
            "entries": [{
                "id": 1,
                "timestamp": 100,
                "actor": "admin",
                "username": "admin",
                "action": "stop.set",
                "result": null,
                "target_type": "config_stop",
            }],
        })
    );
    Ok(())
}
