use super::*;
use crate::bootstrap::storage::Database;
use std::{fs, os::unix::fs::PermissionsExt};

fn private_temp_dir() -> tempfile::TempDir {
    let dir = tempfile::tempdir().unwrap();
    fs::set_permissions(dir.path(), fs::Permissions::from_mode(0o700)).unwrap();
    dir
}

#[tokio::test]
async fn setup_rejects_generic_names_and_accepts_named_human()
-> Result<(), Box<dyn std::error::Error>> {
    for name in ["admin", "root", "agent", "bot"] {
        let dir = private_temp_dir();
        let db = Database::open(&dir.path().join("manager.db")).await?;
        let auth = AuthService::new(db.pool().clone(), false);
        let password = password::random_id()?;
        let result = auth
            .setup(
                Setup {
                    username: Some(name.into()),
                    new_password: password.clone(),
                    confirm_password: password,
                },
                IpAddr::from([127, 0, 0, 1]),
            )
            .await;
        assert!(
            matches!(result, Err(AuthError::Input)),
            "{name} must be rejected"
        );
    }
    let dir = private_temp_dir();
    let db = Database::open(&dir.path().join("manager.db")).await?;
    let auth = AuthService::new(db.pool().clone(), false);
    let password = password::random_id()?;
    auth.setup(
        Setup {
            username: Some("alex.smith".into()),
            new_password: password.clone(),
            confirm_password: password.clone(),
        },
        IpAddr::from([127, 0, 0, 1]),
    )
    .await?;
    let token = auth
        .login(
            Login {
                username: "alex.smith".into(),
                password,
            },
            IpAddr::from([127, 0, 0, 1]),
        )
        .await?;
    for name in ["admin", "root", "agent", "bot"] {
        let result = auth
            .create_user(
                Some(&token),
                Ok(NewUser {
                    username: name.into(),
                    password: password::random_id()?,
                    role: Role::Viewer,
                }),
            )
            .await;
        assert!(
            matches!(result, Err(AuthError::Input)),
            "{name} must be rejected"
        );
    }
    let named = auth
        .create_user(
            Some(&token),
            Ok(NewUser {
                username: "alex.smith2".into(),
                password: password::random_id()?,
                role: Role::Viewer,
            }),
        )
        .await?;
    assert_eq!(named.username, "alex.smith2");
    Ok(())
}

#[tokio::test]
async fn concurrent_setup_creates_one_admin_and_one_audit_event()
-> Result<(), Box<dyn std::error::Error>> {
    let dir = private_temp_dir();
    let db = Database::open(&dir.path().join("data/manager.db")).await?;
    let auth = AuthService::new(db.pool().clone(), false);
    let ip = IpAddr::from([127, 0, 0, 1]);
    let input = || -> Result<Setup, AuthError> {
        let password = password::random_id()?;
        Ok(Setup {
            username: Some("alex.smith".into()),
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
    let db = Database::open(&dir.path().join("data/manager.db")).await?;
    let auth = AuthService::new(db.pool().clone(), false);
    let ip = IpAddr::from([127, 0, 0, 1]);
    let password = password::random_id()?;
    auth.setup(
        Setup {
            username: Some("alex.smith".into()),
            new_password: password.clone(),
            confirm_password: password.clone(),
        },
        ip,
    )
    .await?;
    let token = auth
        .login(
            Login {
                username: "alex.smith".into(),
                password: password.clone(),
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
    sqlx::query(
        "WITH RECURSIVE batch(n) AS (
            SELECT 1 UNION ALL SELECT n + 1 FROM batch WHERE n < 100
         )
         INSERT INTO sessions (token_hash, user_id, expires_at)
         SELECT randomblob(32), users.id, 0 FROM batch CROSS JOIN users",
    )
    .execute(&auth.db)
    .await?;
    let active = auth
        .login(
            Login {
                username: "alex.smith".into(),
                password,
            },
            ip,
        )
        .await?;
    assert!(auth.me(Some(&active)).await.is_ok());
    let sessions: i64 =
        sqlx::query_scalar("SELECT count(*) FROM sessions WHERE expires_at <= unixepoch()")
            .fetch_one(&auth.db)
            .await?;
    assert_eq!(sessions, 1);
    let audit_events: i64 =
        sqlx::query_scalar("SELECT count(*) FROM audit_events WHERE action = 'session.created'")
            .fetch_one(&auth.db)
            .await?;
    assert_eq!(audit_events, 2);
    Ok(())
}

#[tokio::test]
async fn failed_lockout_audit_leaves_the_last_attempt_available()
-> Result<(), Box<dyn std::error::Error>> {
    let dir = tempfile::tempdir()?;
    let db = Database::open(&dir.path().join("data/manager.db")).await?;
    let auth = AuthService::new(db.pool().clone(), false);
    let ip = IpAddr::from([127, 0, 0, 1]);
    let invalid_login = || -> Result<Login, AuthError> {
        Ok(Login {
            username: "admin".into(),
            password: password::random_id()?,
        })
    };
    for _ in 0..9 {
        assert!(matches!(
            auth.login(invalid_login()?, ip).await,
            Err(AuthError::BadCredentials)
        ));
    }
    sqlx::query(
        "CREATE TRIGGER reject_lockout BEFORE INSERT ON audit_events
         WHEN NEW.action = 'auth.lockout' BEGIN SELECT RAISE(ABORT, 'test'); END",
    )
    .execute(&auth.db)
    .await?;
    assert!(matches!(
        auth.login(invalid_login()?, ip).await,
        Err(AuthError::Storage(_))
    ));
    sqlx::query("DROP TRIGGER reject_lockout")
        .execute(&auth.db)
        .await?;
    assert!(matches!(
        auth.login(invalid_login()?, ip).await,
        Err(AuthError::BadCredentials)
    ));
    assert!(matches!(
        auth.login(invalid_login()?, ip).await,
        Err(AuthError::Limited(_))
    ));
    let lockouts: i64 =
        sqlx::query_scalar("SELECT count(*) FROM audit_events WHERE action = 'auth.lockout'")
            .fetch_one(&auth.db)
            .await?;
    assert_eq!(lockouts, 1);
    Ok(())
}

#[test]
fn dev_bench_username_is_reserved_unless_dev_bench_key_is_allowed() {
    for name in ["dev-bench", "DEV-Bench", "Dev-BENCH"] {
        assert!(
            reserved_username(name, false, false),
            "{name} must be reserved"
        );
        assert!(
            reserved_username(name, true, false),
            "{name} must be reserved"
        );
        assert!(
            !reserved_username(name, false, true),
            "{name} must be allowed"
        );
    }
    for name in [" dev-bench", "dev-bench ", " dev-bench "] {
        assert!(!valid_username(name), "{name:?} must be rejected");
    }
    assert!(reserved_username("admin", false, true));
}

#[tokio::test]
async fn create_user_accepts_dev_bench_only_when_dev_bench_key_is_allowed()
-> Result<(), Box<dyn std::error::Error>> {
    for allow_dev_bench_key in [false, true] {
        let dir = private_temp_dir();
        let db = Database::open(&dir.path().join("manager.db")).await?;
        let auth = AuthService::new(db.pool().clone(), allow_dev_bench_key);
        let ip = IpAddr::from([127, 0, 0, 1]);
        let password = password::random_id()?;
        auth.setup(
            Setup {
                username: Some("alex.smith".into()),
                new_password: password.clone(),
                confirm_password: password.clone(),
            },
            ip,
        )
        .await?;
        let token = auth
            .login(
                Login {
                    username: "alex.smith".into(),
                    password,
                },
                ip,
            )
            .await?;
        for name in [" dev-bench ", "dev-bench", "DEV-BENCH"] {
            let result = auth
                .create_user(
                    Some(&token),
                    Ok(NewUser {
                        username: name.into(),
                        password: password::random_id()?,
                        role: Role::Admin,
                    }),
                )
                .await;
            if allow_dev_bench_key && name.trim() == name {
                let user = result?;
                assert_eq!(user.username, name);
                assert!(user.role == Role::Admin);
                break;
            }
            assert!(
                matches!(result, Err(AuthError::Input)),
                "{name:?} must be rejected when allow_dev_bench_key is {allow_dev_bench_key}"
            );
        }
    }
    Ok(())
}
