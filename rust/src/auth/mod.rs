mod limits;
mod password;
mod settings;
mod socket;
pub(crate) mod users;
mod web;

#[cfg(test)]
mod tests;

use std::{
    net::IpAddr,
    sync::{Arc, Mutex, MutexGuard},
};

use serde::{Deserialize, Serialize};
use sqlx::{SqliteConnection, SqlitePool};
use thiserror::Error;
use tokio::sync::{Semaphore, broadcast};

use crate::devices::registry::Vendor;
use limits::Limits;
pub(crate) use settings::{parse_slack_webhook, slack_webhook};
pub(crate) use socket::SocketSession;
pub(crate) use web::{Submission, router, standards};

const SESSION_TTL: i64 = 86_400;
const EXPIRED_SESSION_BATCH: i64 = 100;
const ACTIVE_USER: &str = "SELECT u.id, u.username, u.role, u.enabled
    FROM sessions s JOIN users u ON u.id = s.user_id
    WHERE s.token_hash = ? AND s.revoked_at IS NULL AND s.expires_at > unixepoch() AND u.enabled";
const INSERT_USER: &str = "INSERT INTO users (username, password_hash, role)
    VALUES (?, ?, ?) ON CONFLICT (username) DO NOTHING RETURNING id, username, role, enabled";

#[derive(Debug, Error)]
pub(crate) enum AuthError {
    #[error("Check the submitted fields.")]
    Input,
    #[error("Use a password with at least 12 characters and at most 1024 bytes.")]
    PasswordLength,
    #[error("Enter the same password in both fields.")]
    PasswordMismatch,
    #[error("Setup is complete.")]
    Configured,
    #[error("This username already exists.")]
    Duplicate,
    #[error("User not found.")]
    NotFound,
    #[error("You cannot disable or demote your own admin account.")]
    SelfAccount,
    #[error("At least one active admin account is required.")]
    LastAdmin,
    #[error("Sign in to continue.")]
    Unauthenticated,
    #[error("The username or password is incorrect.")]
    BadCredentials,
    #[error("This action requires an administrator.")]
    Forbidden,
    #[error("Verify with an existing arming key to continue.")]
    ArmingKeyProofRequired,
    #[error("attestation_roots_unconfigured")]
    AttestationRootsUnconfigured,
    #[error("Send this request from the Manager origin.")]
    Origin,
    #[error("The HTTPS proxy must send one client IP in X-Forwarded-For.")]
    ClientIp,
    #[error("Too many attempts. Try again in {0} seconds.")]
    Limited(u64),
    #[error("Authentication is unavailable.")]
    Crypto,
    #[error("The Manager database is unavailable.")]
    Storage(#[from] sqlx::Error),
}

#[derive(Clone, Copy, PartialEq, Deserialize, Serialize, sqlx::Type)]
#[serde(rename_all = "lowercase")]
#[sqlx(rename_all = "lowercase")]
pub(crate) enum Role {
    Admin,
    Operator,
    Viewer,
}

#[derive(Clone, Serialize, sqlx::FromRow)]
struct User {
    id: i64,
    username: String,
    role: Role,
    enabled: bool,
}

#[derive(Deserialize)]
struct Setup {
    #[serde(default)]
    username: Option<String>,
    new_password: String,
    confirm_password: String,
}

#[derive(Deserialize)]
struct Login {
    username: String,
    password: String,
}

#[derive(Deserialize)]
struct NewUser {
    username: String,
    password: String,
    role: Role,
}

#[derive(Clone)]
struct AuthService {
    db: SqlitePool,
    limits: Arc<Mutex<Limits>>,
    hash_slots: Arc<Semaphore>,
    revocations: broadcast::Sender<[u8; 32]>,
    allow_dev_bench_key: bool,
}

impl AuthService {
    fn new(db: SqlitePool, allow_dev_bench_key: bool) -> Self {
        Self {
            db,
            allow_dev_bench_key,
            limits: Arc::default(),
            hash_slots: Arc::new(Semaphore::new(2)),
            revocations: broadcast::channel(32).0,
        }
    }

    fn limits(&self) -> Result<MutexGuard<'_, Limits>, AuthError> {
        self.limits.lock().map_err(|_| AuthError::Crypto)
    }

    async fn configured(&self) -> Result<bool, AuthError> {
        Ok(sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM users)")
            .fetch_one(&self.db)
            .await?)
    }

    async fn setup(&self, input: Setup, ip: IpAddr) -> Result<(), AuthError> {
        if self.configured().await? {
            return Err(AuthError::Configured);
        }
        self.limits()?.setup(ip)?;
        let harness = allow_generic_admin_setup();
        let username = input.username.unwrap_or_else(|| {
            if harness {
                "admin".into()
            } else {
                String::new()
            }
        });
        if !valid_username(&username)
            || reserved_username(&username, harness, self.allow_dev_bench_key)
        {
            return Err(AuthError::Input);
        }
        validate_password(&input.new_password)?;
        if input.new_password != input.confirm_password {
            return Err(AuthError::PasswordMismatch);
        }
        let hash = password::hash(input.new_password, self.hash_slot()?).await?;
        let mut tx = self.db.begin_with("BEGIN IMMEDIATE").await?;
        let inserted = sqlx::query(
            "INSERT INTO users (username, password_hash, role)
             SELECT ?, ?, 'admin' WHERE NOT EXISTS (SELECT 1 FROM users)",
        )
        .bind(&username)
        .bind(hash)
        .execute(&mut *tx)
        .await?;
        if inserted.rows_affected() == 0 {
            return Err(AuthError::Configured);
        }
        Audit::new()?
            .record(&mut tx, Some(&username), "setup.completed", Some(&username))
            .await?;
        tx.commit().await?;
        Ok(())
    }

    async fn login(&self, input: Login, ip: IpAddr) -> Result<String, AuthError> {
        if !valid_username(&input.username) || input.password.len() > password::MAX_BYTES {
            return Err(AuthError::BadCredentials);
        }
        let name = input.username.to_ascii_lowercase();
        // Sleep without the limits mutex or a hash slot, so the delay never blocks other logins.
        let delay = self.limits()?.account_delay(&name);
        if !delay.is_zero() {
            tokio::time::sleep(delay).await;
        }
        let permit = self.hash_slot()?;
        let attempt = self.limits()?.reserve(ip, name.clone())?;
        let account = sqlx::query_as::<_, (i64, String, String)>(
            "SELECT id, username, password_hash FROM users WHERE username = ? AND enabled",
        )
        .bind(&name)
        .fetch_optional(&self.db)
        .await?;
        let (id, username, hash) = account.map_or((0, None, None), |(id, username, hash)| {
            (id, Some(username), Some(hash))
        });
        let valid = password::verify(input.password, hash, permit).await?;
        let audit = Audit::new()?;
        if !valid {
            let mut conn = self.db.acquire().await?;
            audit
                .record(&mut conn, None, "session.rejected", username.as_deref())
                .await?;
            let lockout = self.limits()?.reject(ip, &name, attempt)?;
            if let Some(lockout) = lockout {
                let auth = self.clone();
                // The task keeps the reservation and connection if the request is cancelled.
                tokio::spawn(async move {
                    let result = audit
                        .record(&mut conn, None, "auth.lockout", username.as_deref())
                        .await
                        .map_err(AuthError::from)
                        .and_then(|()| auth.limits()?.lock_name(ip, &name, lockout));
                    if result.is_err() {
                        tracing::error!(request_id = %audit.0, "auth.lockout_failed");
                    }
                    result
                })
                .await
                .map_err(|_| AuthError::Crypto)??;
            }
            return Err(AuthError::BadCredentials);
        }

        let actor = username.as_deref().ok_or(AuthError::Crypto)?;
        let token = password::random_id()?;
        let mut tx = self.db.begin_with("BEGIN IMMEDIATE").await?;
        sqlx::query(
            "DELETE FROM sessions WHERE rowid IN (
                 SELECT rowid FROM sessions WHERE expires_at <= unixepoch()
                 ORDER BY expires_at LIMIT ?
             )",
        )
        .bind(EXPIRED_SESSION_BATCH)
        .execute(&mut *tx)
        .await?;
        sqlx::query(
            "INSERT INTO sessions (token_hash, user_id, expires_at) VALUES (?, ?, unixepoch() + ?)",
        )
        .bind(password::digest(&token).as_slice())
        .bind(id)
        .bind(SESSION_TTL)
        .execute(&mut *tx)
        .await?;
        audit
            .record(&mut tx, Some(actor), "session.created", None)
            .await?;
        tx.commit().await?;
        tracing::info!(name: "session.created", request_id = %audit.0, actor, "session.created");
        self.limits()?.succeed(ip, &name, attempt);
        Ok(token)
    }

    async fn logout(&self, token: Option<&str>) -> Result<(), AuthError> {
        let Some(token) = token else { return Ok(()) };
        let digest = password::digest(token);
        let mut tx = self.db.begin_with("BEGIN IMMEDIATE").await?;
        let actor = sqlx::query_scalar::<_, String>(
            "UPDATE sessions SET revoked_at = unixepoch()
             WHERE token_hash = ? AND revoked_at IS NULL
             RETURNING (SELECT username FROM users WHERE id = sessions.user_id)",
        )
        .bind(digest.as_slice())
        .fetch_optional(&mut *tx)
        .await?;
        if let Some(actor) = actor {
            let audit = Audit::new()?;
            audit
                .record(&mut tx, Some(&actor), "session.revoked", None)
                .await?;
            tx.commit().await?;
            let _ = self.revocations.send(digest);
            tracing::info!(name: "session.revoked", request_id = %audit.0, actor, "session.revoked");
        }
        Ok(())
    }

    async fn me(&self, token: Option<&str>) -> Result<User, AuthError> {
        authenticate(&mut *self.db.acquire().await?, token, false).await
    }

    async fn list_users(&self, token: Option<&str>) -> Result<Vec<User>, AuthError> {
        let mut tx = self.db.begin().await?;
        authenticate(&mut tx, token, true).await?;
        let users = sqlx::query_as("SELECT id, username, role, enabled FROM users ORDER BY id")
            .fetch_all(&mut *tx)
            .await?;
        Ok(users)
    }

    async fn create_user(
        &self,
        token: Option<&str>,
        input: Result<NewUser, AuthError>,
    ) -> Result<User, AuthError> {
        authenticate(&mut *self.db.acquire().await?, token, true).await?;
        let input = input?;
        if !valid_username(&input.username)
            || reserved_username(
                &input.username,
                allow_generic_admin_setup(),
                self.allow_dev_bench_key,
            )
        {
            return Err(AuthError::Input);
        }
        validate_password(&input.password)?;
        let hash = password::hash(input.password, self.hash_slot()?).await?;
        let mut tx = self.db.begin_with("BEGIN IMMEDIATE").await?;
        let actor = authenticate(&mut tx, token, true).await?;
        let user: User = sqlx::query_as(INSERT_USER)
            .bind(input.username)
            .bind(hash)
            .bind(input.role)
            .fetch_optional(&mut *tx)
            .await?
            .ok_or(AuthError::Duplicate)?;
        Audit::new()?
            .record(
                &mut tx,
                Some(&actor.username),
                "user.created",
                Some(&user.username),
            )
            .await?;
        tx.commit().await?;
        Ok(user)
    }
}

fn allow_generic_admin_setup() -> bool {
    std::env::var("MANAGER_ALLOW_GENERIC_ADMIN_SETUP").as_deref() == Ok("1")
}

/// `dev-bench` is reserved unless the lab instance sets `MANAGER_ALLOW_DEV_BENCH_KEY`.
fn reserved_username(username: &str, allow_generic: bool, allow_dev_bench_key: bool) -> bool {
    if username.eq_ignore_ascii_case(crate::arming::DEV_BENCH_USERNAME) {
        return !allow_dev_bench_key;
    }
    !allow_generic && is_generic_username(username)
}

fn is_generic_username(username: &str) -> bool {
    matches!(
        username.to_ascii_lowercase().as_str(),
        "admin"
            | "administrator"
            | "root"
            | "operator"
            | "user"
            | "guest"
            | "service"
            | "agent"
            | "bot"
            | "system"
            | "test"
    )
}

async fn authenticate(
    conn: &mut SqliteConnection,
    token: Option<&str>,
    admin: bool,
) -> Result<User, AuthError> {
    let token = token.ok_or(AuthError::Unauthenticated)?;
    let user: User = sqlx::query_as(ACTIVE_USER)
        .bind(password::digest(token).as_slice())
        .fetch_optional(conn)
        .await?
        .ok_or(AuthError::Unauthenticated)?;
    if admin && user.role != Role::Admin {
        return Err(AuthError::Forbidden);
    }
    Ok(user)
}

fn valid_username(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 64
        && name
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || b"_.-".contains(&byte))
}

pub(crate) fn usable_login(username: &str, hash: &str) -> bool {
    valid_username(username) && password::supported_hash(hash)
}

fn validate_password(password: &str) -> Result<(), AuthError> {
    if password.len() > password::MAX_BYTES || password.chars().take(12).count() < 12 {
        return Err(AuthError::PasswordLength);
    }
    Ok(())
}

#[derive(Clone)]
pub(crate) struct InventoryActor(User);

impl InventoryActor {
    pub(crate) fn identity(&self) -> (i64, &str) {
        (self.0.id, &self.0.username)
    }

    #[cfg(test)]
    pub(crate) fn for_test() -> Self {
        Self(User {
            id: 1,
            username: "test-operator".into(),
            role: Role::Operator,
            enabled: true,
        })
    }

    #[cfg(test)]
    pub(crate) fn viewer_for_test() -> Self {
        Self(User {
            id: 3,
            username: "test-viewer".into(),
            role: Role::Viewer,
            enabled: true,
        })
    }

    #[cfg(test)]
    pub(crate) fn admin_for_test() -> Self {
        Self::named_admin_for_test("test-admin")
    }

    #[cfg(test)]
    pub(crate) fn named_admin_for_test(username: &str) -> Self {
        Self(User {
            id: 2,
            username: username.into(),
            role: Role::Admin,
            enabled: true,
        })
    }

    pub(crate) fn is_admin(&self) -> bool {
        self.0.role == Role::Admin
    }

    pub(crate) fn can_write(&self) -> bool {
        matches!(self.0.role, Role::Admin | Role::Operator)
    }

    pub(crate) async fn record(
        &self,
        conn: &mut SqliteConnection,
        action: &str,
        id: i64,
    ) -> Result<(), AuthError> {
        Audit::new()?
            .record(conn, Some(&self.0.username), action, Some(&id.to_string()))
            .await?;
        Ok(())
    }
}

#[derive(Clone)]
struct Audit(String);

#[derive(Clone)]
pub(crate) struct Admin {
    actor: String,
    audit: Audit,
}

impl Admin {
    pub(crate) fn username(&self) -> &str {
        &self.actor
    }

    pub(crate) fn request_id(&self) -> &str {
        &self.audit.0
    }

    fn new(actor: String) -> Result<Self, AuthError> {
        Ok(Self {
            actor,
            audit: Audit::new()?,
        })
    }

    pub(crate) async fn record_consumed_grant(
        &self,
        conn: &mut SqliteConnection,
        grant_id: i64,
    ) -> Result<(), sqlx::Error> {
        if !crate::arming::dev_bench_grant(conn, grant_id).await? {
            return self.record(conn, "arming.grant_consumed", grant_id).await;
        }
        sqlx::query(
            "INSERT INTO audit_events(actor,request_id,action,target,detail_json)
            VALUES (?,?,'arming.grant_consumed',?,json_object('dev_bench_key',json('true')))",
        )
        .bind(self.username())
        .bind(self.request_id())
        .bind(grant_id.to_string())
        .execute(conn)
        .await?;
        Ok(())
    }

    /// Resolve the admin who armed this rollout plan, for worker audit.
    ///
    /// Returns `None` when no live grant from an enabled admin with a
    /// non-revoked key matches the plan, window, and first-step rule.
    pub(crate) async fn for_armed_rollout(
        pool: &SqlitePool,
        rollout_id: i64,
        plan_digest: &str,
        window_key: &str,
        first_step: bool,
    ) -> Result<Option<Self>, AuthError> {
        let username: Option<String> = sqlx::query_scalar(
            "SELECT u.username FROM armed_grants g \
             JOIN hardware_keys k ON k.id=g.key_id AND k.revoked_at IS NULL \
             JOIN users u ON u.id=g.user_id AND u.enabled=1 AND u.role='admin' \
             LEFT JOIN armed_grant_dispatch_bindings b ON b.grant_id=g.id \
             WHERE g.plan_digest=? AND g.window_key=? AND g.revoked_at IS NULL \
             AND g.expires_at>unixepoch() AND ((g.consumed_at IS NULL AND b.grant_id IS NULL) \
                OR (b.job_kind=? AND b.job_id=?)) \
             AND (?=0 OR g.consumed_at IS NULL) ORDER BY g.armed_at DESC LIMIT 1",
        )
        .bind(plan_digest)
        .bind(window_key)
        .bind(crate::arming::DispatchJobKind::FirmwareRollout.as_str())
        .bind(rollout_id)
        .bind(i64::from(first_step))
        .fetch_optional(pool)
        .await?;
        username.map(Self::new).transpose()
    }

    pub(crate) fn name(&self) -> &str {
        &self.actor
    }

    pub(crate) async fn record(
        &self,
        conn: &mut SqliteConnection,
        action: &str,
        target: i64,
    ) -> Result<(), sqlx::Error> {
        self.audit
            .record(conn, Some(&self.actor), action, Some(&target.to_string()))
            .await
    }

    #[cfg(test)]
    pub(crate) fn for_test() -> Self {
        Self::named_for_test("test-admin")
    }

    #[cfg(test)]
    pub(crate) fn named_for_test(username: &str) -> Self {
        Self::new(username.into()).unwrap()
    }
}

impl Audit {
    fn new() -> Result<Self, AuthError> {
        Ok(Self(password::random_id()?))
    }

    async fn record(
        &self,
        conn: &mut SqliteConnection,
        actor: Option<&str>,
        action: &str,
        target: Option<&str>,
    ) -> Result<(), sqlx::Error> {
        sqlx::query(
            "INSERT INTO audit_events (actor, request_id, action, target) VALUES (?, ?, ?, ?)",
        )
        .bind(actor)
        .bind(&self.0)
        .bind(action)
        .bind(target)
        .execute(conn)
        .await?;
        Ok(())
    }
}

pub(crate) fn request_id() -> Result<String, AuthError> {
    password::random_id()
}
