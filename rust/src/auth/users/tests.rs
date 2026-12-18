use super::*;
use crate::{
    auth::{Login, NewUser, Role, Setup, User, password},
    bootstrap::storage::Database,
};
use std::net::IpAddr;

type TestResult = Result<(), Box<dyn std::error::Error>>;

async fn harness() -> TestResult2 {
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
                password,
            },
            ip,
        )
        .await?;
    Ok((dir, auth, token))
}

type TestResult2 = Result<(tempfile::TempDir, AuthService, String), Box<dyn std::error::Error>>;

async fn make_user(
    auth: &AuthService,
    token: &str,
    username: &str,
    role: Role,
) -> Result<(User, String), Box<dyn std::error::Error>> {
    let password = password::random_id()?;
    let user = auth
        .create_user(
            Some(token),
            Ok(NewUser {
                username: username.into(),
                password: password.clone(),
                role,
            }),
        )
        .await?;
    let user_token = auth
        .login(
            Login {
                username: username.into(),
                password,
            },
            IpAddr::from([127, 0, 0, 1]),
        )
        .await?;
    Ok((user, user_token))
}

fn patch_role(role: Role) -> PatchUser {
    PatchUser {
        role: Some(role),
        disabled: None,
        enabled: None,
    }
}

fn patch_disabled(disabled: bool) -> PatchUser {
    PatchUser {
        role: None,
        disabled: Some(disabled),
        enabled: None,
    }
}

#[tokio::test]
async fn admin_changes_another_users_role_and_audits_it() -> TestResult {
    let (_dir, auth, token) = harness().await?;
    let (target, _) = make_user(&auth, &token, "jordan.lee", Role::Operator).await?;
    let updated = auth
        .update_user(Some(&token), target.id, Ok(patch_role(Role::Viewer)))
        .await?;
    assert!(matches!(updated.role, Role::Viewer));
    assert!(!updated.disabled);
    assert!(updated.enabled);
    let promoted = auth
        .update_user(Some(&token), target.id, Ok(patch_role(Role::Admin)))
        .await?;
    assert!(matches!(promoted.role, Role::Admin));
    let audits: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM audit_events WHERE action = 'user.updated' AND target = 'jordan.lee'",
    )
    .fetch_one(&auth.db)
    .await?;
    assert_eq!(audits, 2);
    Ok(())
}

#[tokio::test]
async fn admin_disables_user_and_revokes_sessions_immediately() -> TestResult {
    let (_dir, auth, token) = harness().await?;
    let (target, target_token) = make_user(&auth, &token, "jordan.lee", Role::Operator).await?;
    assert!(auth.me(Some(&target_token)).await.is_ok());
    let updated = auth
        .update_user(Some(&token), target.id, Ok(patch_disabled(true)))
        .await?;
    assert!(updated.disabled);
    assert!(!updated.enabled);
    assert!(matches!(
        auth.me(Some(&target_token)).await,
        Err(AuthError::Unauthenticated)
    ));
    let sessions: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM sessions WHERE user_id = ?")
        .bind(target.id)
        .fetch_one(&auth.db)
        .await?;
    assert_eq!(sessions, 0);
    let audits: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM audit_events WHERE action = 'user.disabled' AND target = 'jordan.lee'",
    )
    .fetch_one(&auth.db)
    .await?;
    assert_eq!(audits, 1);

    let enabled = auth
        .update_user(Some(&token), target.id, Ok(patch_disabled(false)))
        .await?;
    assert!(!enabled.disabled);
    let audits: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM audit_events WHERE action = 'user.enabled' AND target = 'jordan.lee'",
    )
    .fetch_one(&auth.db)
    .await?;
    assert_eq!(audits, 1);
    Ok(())
}

#[tokio::test]
async fn self_disable_and_self_demote_are_rejected() -> TestResult {
    let (_dir, auth, token) = harness().await?;
    // A second active admin keeps the last-admin guard out of this case.
    make_user(&auth, &token, "second.admin", Role::Admin).await?;
    let me = auth.me(Some(&token)).await?;
    assert!(matches!(
        auth.update_user(Some(&token), me.id, Ok(patch_disabled(true)))
            .await,
        Err(AuthError::SelfAccount)
    ));
    assert!(matches!(
        auth.update_user(Some(&token), me.id, Ok(patch_role(Role::Operator)))
            .await,
        Err(AuthError::SelfAccount)
    ));
    assert_eq!(
        AuthError::SelfAccount.to_string(),
        "You cannot disable or demote your own admin account."
    );
    Ok(())
}

#[test]
fn last_active_admin_guard_rejects_demotion_and_disable() {
    let target = Target {
        id: 9,
        role: Role::Admin,
        enabled: true,
    };
    assert!(matches!(
        validate_transition(1, target, Role::Viewer, true, 1),
        Err(AuthError::LastAdmin)
    ));
    assert!(matches!(
        validate_transition(1, target, Role::Admin, false, 1),
        Err(AuthError::LastAdmin)
    ));
    assert!(validate_transition(1, target, Role::Viewer, true, 2).is_ok());
    assert_eq!(
        AuthError::LastAdmin.to_string(),
        "At least one active admin account is required."
    );
}

#[tokio::test]
async fn sole_admin_cannot_be_demoted_or_disabled_via_service() -> TestResult {
    let (_dir, auth, token) = harness().await?;
    let me = auth.me(Some(&token)).await?;
    // The sole admin is also the actor, so the self guard fires first;
    // either way the request must fail closed with a conflict.
    assert!(matches!(
        auth.update_user(Some(&token), me.id, Ok(patch_role(Role::Viewer)))
            .await,
        Err(AuthError::SelfAccount | AuthError::LastAdmin)
    ));
    let still_admin: String = sqlx::query_scalar("SELECT role FROM users WHERE id = ?")
        .bind(me.id)
        .fetch_one(&auth.db)
        .await?;
    assert_eq!(still_admin, "admin");
    Ok(())
}

#[tokio::test]
async fn non_admin_and_unknown_and_empty_patch_are_rejected() -> TestResult {
    let (_dir, auth, token) = harness().await?;
    let (operator, operator_token) = make_user(&auth, &token, "ops.person", Role::Operator).await?;
    let (viewer_target, _) = make_user(&auth, &token, "view.person", Role::Viewer).await?;
    assert!(matches!(
        auth.update_user(
            Some(&operator_token),
            viewer_target.id,
            Ok(patch_role(Role::Admin))
        )
        .await,
        Err(AuthError::Forbidden)
    ));
    assert!(matches!(
        auth.update_user(Some(&operator_token), operator.id, Ok(patch_disabled(true)))
            .await,
        Err(AuthError::Forbidden)
    ));
    assert!(matches!(
        auth.update_user(Some(&token), 999_999, Ok(patch_role(Role::Viewer)))
            .await,
        Err(AuthError::NotFound)
    ));
    assert!(matches!(
        auth.update_user(
            Some(&token),
            operator.id,
            Ok(PatchUser {
                role: None,
                disabled: None,
                enabled: None,
            })
        )
        .await,
        Err(AuthError::Input)
    ));
    Ok(())
}

fn patch_enabled(enabled: bool) -> PatchUser {
    PatchUser {
        role: None,
        disabled: None,
        enabled: Some(enabled),
    }
}

async fn insert_armed_grant(
    auth: &AuthService,
    user_id: i64,
    key_id: i64,
) -> Result<(), Box<dyn std::error::Error>> {
    sqlx::query(
        "INSERT INTO hardware_keys (id, user_id, credential_id, public_key_sec1, label) \
         VALUES (?, ?, ?, ?, ?)",
    )
    .bind(key_id)
    .bind(user_id)
    .bind(key_id.to_le_bytes().repeat(4))
    .bind(vec![2u8; 65])
    .bind(format!("test-key-{key_id}"))
    .execute(&auth.db)
    .await?;
    sqlx::query(
        "INSERT INTO armed_grants (plan_digest, window_key, key_id, user_id, sign_count, armed_at, expires_at) \
         VALUES (?, '2026-12-12', ?, ?, 1, unixepoch(), unixepoch() + 3600)",
    )
    .bind("ab".repeat(32))
    .bind(key_id)
    .bind(user_id)
    .execute(&auth.db)
    .await?;
    Ok(())
}

async fn grant_revoked_at(auth: &AuthService, user_id: i64) -> TestResult2Opt {
    Ok(
        sqlx::query_scalar("SELECT revoked_at FROM armed_grants WHERE user_id = ?")
            .bind(user_id)
            .fetch_one(&auth.db)
            .await?,
    )
}

type TestResult2Opt = Result<Option<i64>, Box<dyn std::error::Error>>;

#[tokio::test]
async fn disabling_or_demoting_admin_revokes_grants_and_broadcasts_revocation() -> TestResult {
    let (_dir, auth, token) = harness().await?;
    // Disabling an admin revokes the active grant and broadcasts its session digest.
    let (victim, victim_token) = make_user(&auth, &token, "victim.admin", Role::Admin).await?;
    insert_armed_grant(&auth, victim.id, 1).await?;
    assert!(grant_revoked_at(&auth, victim.id).await?.is_none());
    let expected: Vec<u8> = sqlx::query_scalar("SELECT token_hash FROM sessions WHERE user_id = ?")
        .bind(victim.id)
        .fetch_one(&auth.db)
        .await?;
    let mut rx = auth.revocations.subscribe();
    auth.update_user(Some(&token), victim.id, Ok(patch_disabled(true)))
        .await?;
    assert!(grant_revoked_at(&auth, victim.id).await?.is_some());
    let broadcast = tokio::time::timeout(std::time::Duration::from_secs(5), rx.recv()).await?;
    let broadcast = broadcast?;
    assert_eq!(broadcast.as_slice(), expected.as_slice());
    assert_eq!(broadcast.len(), 32);
    let _ = victim_token;

    // Demoting an admin (without disabling) also revokes the active grant.
    let (demoted, _) = make_user(&auth, &token, "demoted.admin", Role::Admin).await?;
    insert_armed_grant(&auth, demoted.id, 2).await?;
    assert!(grant_revoked_at(&auth, demoted.id).await?.is_none());
    auth.update_user(Some(&token), demoted.id, Ok(patch_role(Role::Operator)))
        .await?;
    assert!(grant_revoked_at(&auth, demoted.id).await?.is_some());
    Ok(())
}

#[tokio::test]
async fn contradictory_disabled_and_enabled_rejected_and_enabled_false_disables() -> TestResult {
    let (_dir, auth, token) = harness().await?;
    let (target, _) = make_user(&auth, &token, "jordan.lee", Role::Operator).await?;
    assert!(matches!(
        auth.update_user(
            Some(&token),
            target.id,
            Ok(PatchUser {
                role: None,
                disabled: Some(true),
                enabled: Some(true),
            })
        )
        .await,
        Err(AuthError::Input)
    ));
    let updated = auth
        .update_user(Some(&token), target.id, Ok(patch_enabled(false)))
        .await?;
    assert!(updated.disabled);
    assert!(!updated.enabled);
    // A no-op patch (same role, already disabled) succeeds without a spurious audit row.
    let audits_before: i64 =
        sqlx::query_scalar("SELECT COUNT(*) FROM audit_events WHERE target = 'jordan.lee'")
            .fetch_one(&auth.db)
            .await?;
    let noop = auth
        .update_user(
            Some(&token),
            target.id,
            Ok(PatchUser {
                role: Some(Role::Operator),
                disabled: None,
                enabled: Some(false),
            }),
        )
        .await?;
    assert!(noop.disabled);
    assert!(!noop.enabled);
    let audits_after: i64 =
        sqlx::query_scalar("SELECT COUNT(*) FROM audit_events WHERE target = 'jordan.lee'")
            .fetch_one(&auth.db)
            .await?;
    assert_eq!(audits_before, audits_after);
    Ok(())
}

#[test]
fn unknown_patch_fields_are_rejected_by_serde() {
    assert!(serde_json::from_str::<PatchUser>(r#"{"role":"viewer","bogus":true}"#).is_err());
    assert!(serde_json::from_str::<PatchUser>(r#"{"disabled":true}"#).is_ok());
    assert!(serde_json::from_str::<PatchUser>(r#"{"role":"superuser"}"#).is_err());
}

#[tokio::test]
async fn demoting_admin_revokes_already_consumed_bound_grants() -> TestResult {
    let (_dir, auth, token) = harness().await?;
    let (victim, _) = make_user(&auth, &token, "bound.admin", Role::Admin).await?;
    insert_armed_grant(&auth, victim.id, 9).await?;
    // Simulate a rollout-bound grant: consumed and bound to a dispatch.
    sqlx::query("UPDATE armed_grants SET consumed_at = unixepoch() WHERE user_id = ?")
        .bind(victim.id)
        .execute(&auth.db)
        .await?;
    assert!(grant_revoked_at(&auth, victim.id).await?.is_none());
    auth.update_user(Some(&token), victim.id, Ok(patch_role(Role::Viewer)))
        .await?;
    assert!(grant_revoked_at(&auth, victim.id).await?.is_some());
    Ok(())
}
