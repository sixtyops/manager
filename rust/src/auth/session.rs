use sqlx::{SqliteConnection, SqlitePool};

use super::{AuthError, Role, User, password};

const ACTIVE_USER: &str = "SELECT u.id, u.username, u.role, u.enabled
    FROM sessions s JOIN users u ON u.id = s.user_id
    WHERE s.token_hash = ? AND s.revoked_at IS NULL AND s.expires_at > unixepoch() AND u.enabled";

#[derive(Clone)]
pub(crate) struct AdminSession(pub(super) [u8; 32]);

impl AdminSession {
    #[cfg(test)]
    pub(crate) async fn for_test(db: &SqlitePool, username: &str) -> Self {
        let session = Self(password::digest("restore-test-session"));
        sqlx::query(
            "INSERT INTO sessions (token_hash, user_id, expires_at)
             SELECT ?, id, unixepoch()+300 FROM users WHERE username=?",
        )
        .bind(session.0.as_slice())
        .bind(username)
        .execute(db)
        .await
        .unwrap();
        session
    }

    pub(crate) async fn revalidate(&self, db: &SqlitePool) -> Result<(), AuthError> {
        authenticate_hash(&mut *db.acquire().await?, &self.0, true).await?;
        Ok(())
    }
}

pub(super) async fn authenticate(
    conn: &mut SqliteConnection,
    token: Option<&str>,
    admin: bool,
) -> Result<User, AuthError> {
    let token = token.ok_or(AuthError::Unauthenticated)?;
    authenticate_hash(conn, &password::digest(token), admin).await
}

pub(super) async fn authenticate_hash(
    conn: &mut SqliteConnection,
    token_hash: &[u8; 32],
    admin: bool,
) -> Result<User, AuthError> {
    let user: User = sqlx::query_as(ACTIVE_USER)
        .bind(token_hash.as_slice())
        .fetch_optional(conn)
        .await?
        .ok_or(AuthError::Unauthenticated)?;
    if admin && user.role != Role::Admin {
        return Err(AuthError::Forbidden);
    }
    Ok(user)
}
