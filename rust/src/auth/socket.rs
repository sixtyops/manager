use std::time::Duration;

use jiff::Timestamp;
use tokio::{
    sync::broadcast,
    time::{Instant, sleep_until},
};

use super::{AuthError, AuthService, password};

#[derive(Clone)]
pub(crate) struct SocketSession {
    auth: AuthService,
    digest: [u8; 32],
    deadline: Instant,
}

impl AuthService {
    pub(super) async fn socket_session(&self, token: &str) -> Result<SocketSession, AuthError> {
        let digest = password::digest(token);
        let expires_at = self.socket_expiry(digest).await?;
        let millis = expires_at.saturating_mul(1000) - Timestamp::now().as_millisecond();
        let remaining = u64::try_from(millis).map_err(|_| AuthError::Unauthenticated)?;
        Ok(SocketSession {
            auth: self.clone(),
            digest,
            deadline: Instant::now() + Duration::from_millis(remaining),
        })
    }

    async fn socket_expiry(&self, digest: [u8; 32]) -> Result<i64, AuthError> {
        sqlx::query_scalar(
            "SELECT s.expires_at FROM sessions s JOIN users u ON u.id = s.user_id
             WHERE s.token_hash = ? AND s.revoked_at IS NULL AND s.expires_at > unixepoch()
               AND u.enabled",
        )
        .bind(digest.as_slice())
        .fetch_optional(&self.db)
        .await?
        .ok_or(AuthError::Unauthenticated)
    }
}

impl SocketSession {
    pub(crate) async fn invalidated(&self) {
        let mut revoked = self.auth.revocations.subscribe();
        let watch_revocations = async {
            while match revoked.recv().await {
                Ok(digest) => digest != self.digest,
                Err(broadcast::error::RecvError::Lagged(_)) => {
                    self.auth.socket_expiry(self.digest).await.is_ok()
                }
                Err(broadcast::error::RecvError::Closed) => false,
            } {}
        };
        tokio::select! {
            () = sleep_until(self.deadline) => {}
            () = watch_revocations => {}
        }
    }

    pub(crate) async fn validate(&self) -> Result<(), AuthError> {
        if Instant::now() >= self.deadline {
            return Err(AuthError::Unauthenticated);
        }
        self.auth.socket_expiry(self.digest).await.map(|_| ())
    }
}

#[cfg(test)]
mod tests {
    use std::net::IpAddr;

    use tokio::time::timeout;

    use super::*;
    use crate::{
        auth::{Login, Setup},
        bootstrap::storage::Database,
    };

    #[tokio::test]
    async fn open_subscription_stops_when_its_session_expires()
    -> Result<(), Box<dyn std::error::Error>> {
        let dir = tempfile::tempdir()?;
        let db = Database::open(&dir.path().join("data/manager.db")).await?;
        let auth = AuthService::new(db.pool().clone(), false);
        let ip = IpAddr::from([127, 0, 0, 1]);
        let passphrase = password::random_id()?;
        auth.setup(
            Setup {
                username: Some("alex.smith".into()),
                new_password: passphrase.clone(),
                confirm_password: passphrase.clone(),
            },
            ip,
        )
        .await?;
        let token = auth
            .login(
                Login {
                    username: "alex.smith".into(),
                    password: passphrase,
                },
                ip,
            )
            .await?;

        let mut session = auth.socket_session(&token).await?;
        assert!(session.validate().await.is_ok());
        session.deadline = Instant::now();
        timeout(Duration::from_secs(1), session.invalidated()).await?;
        assert!(matches!(
            session.validate().await,
            Err(AuthError::Unauthenticated)
        ));
        Ok(())
    }
}
