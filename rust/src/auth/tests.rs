use super::*;
use crate::bootstrap::storage::Database;

#[tokio::test]
async fn concurrent_setup_creates_one_admin_and_one_audit_event()
-> Result<(), Box<dyn std::error::Error>> {
    let dir = tempfile::tempdir()?;
    let db = Database::open(&dir.path().join("manager.db")).await?;
    let auth = AuthService::new(db.pool().clone());
    let ip = IpAddr::from([127, 0, 0, 1]);
    let input = || -> Result<Setup, AuthError> {
        let password = password::random_id()?;
        Ok(Setup {
            new_password: password.clone(),
            confirm_password: password,
        })
    };
    let (first, second) = tokio::join!(auth.setup(input()?, ip), auth.setup(input()?, ip));
    assert!(matches!(
        (first, second),
        (Ok(()), Err(AuthError::Configured)) | (Err(AuthError::Configured), Ok(()))
    ));
    let count: i64 = sqlx::query_scalar("SELECT count(*) FROM users WHERE role = 'admin'")
        .fetch_one(&auth.db)
        .await?;
    assert_eq!(count, 1);
    let count: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM audit_events WHERE action = 'setup.completed' AND request_id != ''",
    )
    .fetch_one(&auth.db)
    .await?;
    assert_eq!(count, 1);
    Ok(())
}

#[tokio::test]
async fn expired_session_stops_authorizing_requests() -> Result<(), Box<dyn std::error::Error>> {
    let dir = tempfile::tempdir()?;
    let db = Database::open(&dir.path().join("manager.db")).await?;
    let auth = AuthService::new(db.pool().clone());
    let ip = IpAddr::from([127, 0, 0, 1]);
    let password = password::random_id()?;
    auth.setup(
        Setup {
            new_password: password.clone(),
            confirm_password: password.clone(),
        },
        ip,
    )
    .await?;
    let token = auth
        .login(
            Login {
                username: "admin".into(),
                password,
            },
            ip,
        )
        .await?;
    assert!(auth.me(Some(&token)).await.is_ok());
    sqlx::query("UPDATE sessions SET expires_at = unixepoch()")
        .execute(&auth.db)
        .await?;
    assert!(matches!(
        auth.me(Some(&token)).await,
        Err(AuthError::Unauthenticated)
    ));
    Ok(())
}
