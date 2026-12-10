use sqlx::{Row, SqlitePool, sqlite::SqliteRow};
use thiserror::Error;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum State {
    Eligible,
    Staging,
    Staged,
    Activating,
    Rebooting,
    Reconnecting,
    Verifying,
    Succeeded,
    Failed,
    Held,
}

impl State {
    fn as_str(self) -> &'static str {
        match self {
            Self::Eligible => "eligible",
            Self::Staging => "staging",
            Self::Staged => "staged",
            Self::Activating => "activating",
            Self::Rebooting => "rebooting",
            Self::Reconnecting => "reconnecting",
            Self::Verifying => "verifying",
            Self::Succeeded => "succeeded",
            Self::Failed => "failed",
            Self::Held => "held",
        }
    }
    fn parse(value: &str) -> Option<Self> {
        Some(match value {
            "eligible" => Self::Eligible,
            "staging" => Self::Staging,
            "staged" => Self::Staged,
            "activating" => Self::Activating,
            "rebooting" => Self::Rebooting,
            "reconnecting" => Self::Reconnecting,
            "verifying" => Self::Verifying,
            "succeeded" => Self::Succeeded,
            "failed" => Self::Failed,
            "held" => Self::Held,
            _ => return None,
        })
    }
    fn allows(self, next: Self) -> bool {
        matches!(
            (self, next),
            (Self::Eligible, Self::Staging | Self::Failed | Self::Held)
                | (Self::Staging, Self::Staged | Self::Failed | Self::Held)
                | (Self::Staged, Self::Activating | Self::Held)
                | (Self::Activating, Self::Rebooting | Self::Held)
                | (Self::Rebooting, Self::Reconnecting | Self::Held)
                | (Self::Reconnecting, Self::Verifying | Self::Held)
                | (Self::Verifying, Self::Succeeded | Self::Held)
        )
    }
}

#[derive(Debug, Error)]
pub(super) enum AttemptError {
    #[error("firmware attempt transition is not allowed")]
    Transition,
    #[error("firmware attempt is missing or changed")]
    Stale,
    #[error(transparent)]
    Database(#[from] sqlx::Error),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct Attempt {
    pub id: i64,
    pub device_id: i64,
    pub artifact_sha256: String,
    pub model: String,
    pub starting_version: String,
    pub target_version: String,
    pub state: State,
}

impl TryFrom<SqliteRow> for Attempt {
    type Error = AttemptError;
    fn try_from(row: SqliteRow) -> Result<Self, Self::Error> {
        let state: String = row.try_get("state")?;
        Ok(Self {
            id: row.try_get("id")?,
            device_id: row.try_get("device_id")?,
            artifact_sha256: row.try_get("artifact_sha256")?,
            model: row.try_get("model")?,
            starting_version: row.try_get("starting_version")?,
            target_version: row.try_get("target_version")?,
            state: State::parse(&state).ok_or(AttemptError::Transition)?,
        })
    }
}

impl Attempt {
    pub(super) async fn load_active(db: &SqlitePool) -> Result<Vec<Self>, AttemptError> {
        let rows = sqlx::query(
            "SELECT * FROM firmware_attempts WHERE state NOT IN ('succeeded','failed') ORDER BY id",
        )
        .fetch_all(db)
        .await?;
        rows.into_iter().map(Self::try_from).collect()
    }

    pub(super) async fn load(db: &SqlitePool, id: i64) -> Result<Self, AttemptError> {
        let row = sqlx::query("SELECT * FROM firmware_attempts WHERE id=?")
            .bind(id)
            .fetch_one(db)
            .await?;
        Self::try_from(row)
    }
    pub(super) async fn transition(
        &mut self,
        db: &SqlitePool,
        next: State,
        outcome: Option<&str>,
    ) -> Result<(), AttemptError> {
        if !self.state.allows(next) {
            return Err(AttemptError::Transition);
        }
        let result = sqlx::query("UPDATE firmware_attempts SET state=?, outcome=?, updated_at=strftime('%Y-%m-%dT%H:%M:%fZ','now') WHERE id=? AND state=?")
            .bind(next.as_str()).bind(outcome).bind(self.id).bind(self.state.as_str()).execute(db).await?;
        if result.rows_affected() != 1 {
            return Err(AttemptError::Stale);
        }
        self.state = next;
        Ok(())
    }
}


#[cfg(test)]
mod tests {
    use sqlx::{SqlitePool, sqlite::SqlitePoolOptions};

    use super::{Attempt, AttemptError, State};

    async fn database() -> SqlitePool {
        let db = SqlitePoolOptions::new()
            .max_connections(1)
            .connect("sqlite::memory:")
            .await
            .unwrap();
        sqlx::migrate!().run(&db).await.unwrap();
        sqlx::query("INSERT INTO firmware_artifacts (sha256, filename, size) VALUES ('aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa', 'test.bin', 1)")
            .execute(&db)
            .await
            .unwrap();
        db
    }

    async fn insert(db: &SqlitePool, state: &str) -> i64 {
        sqlx::query_scalar("INSERT INTO firmware_attempts (device_id, artifact_sha256, model, starting_version, target_version, state) SELECT coalesce(max(device_id), 0) + 1, 'aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa', 'model', '1', '2', ? FROM firmware_attempts RETURNING id")
            .bind(state)
            .fetch_one(db)
            .await
            .unwrap()
    }

    #[tokio::test]
    async fn transitions_enforce_contract_and_reject_stale_updates() {
        let db = database().await;
        let id = insert(&db, "eligible").await;
        let mut attempt = Attempt::load(&db, id).await.unwrap();
        let stale = attempt.clone();
        attempt.transition(&db, State::Staging, None).await.unwrap();
        assert_eq!(attempt.state, State::Staging);
        assert!(matches!(
            attempt.transition(&db, State::Succeeded, None).await,
            Err(AttemptError::Transition)
        ));
        let mut stale = stale;
        assert!(matches!(
            stale.transition(&db, State::Failed, Some("failed")).await,
            Err(AttemptError::Stale)
        ));
    }

    #[tokio::test]
    async fn each_active_state_reloads_after_restart_and_terminals_do_not() {
        let db = database().await;
        let active = [
            "eligible",
            "staging",
            "staged",
            "activating",
            "rebooting",
            "reconnecting",
            "verifying",
            "held",
        ];
        for state in active {
            insert(&db, state).await;
        }
        insert(&db, "succeeded").await;
        insert(&db, "failed").await;
        let reloaded = Attempt::load_active(&db).await.unwrap();
        assert_eq!(reloaded.len(), active.len());
        assert_eq!(
            reloaded
                .iter()
                .map(|attempt| attempt.state)
                .collect::<Vec<_>>(),
            active.map(|state| State::parse(state).unwrap())
        );
    }

    #[tokio::test]
    async fn invalid_persisted_state_fails_reload_closed() {
        let db = database().await;
        let id = insert(&db, "eligible").await;
        sqlx::query("PRAGMA ignore_check_constraints = ON")
            .execute(&db)
            .await
            .unwrap();
        sqlx::query("UPDATE firmware_attempts SET state='unknown' WHERE id=?")
            .bind(id)
            .execute(&db)
            .await
            .unwrap();
        assert!(matches!(
            Attempt::load_active(&db).await,
            Err(AttemptError::Transition)
        ));
    }

    #[tokio::test]
    async fn migration_enforces_state_and_one_active_attempt_per_device() {
        let db = database().await;
        insert(&db, "eligible").await;
        assert!(insert_result(&db, 1, "staging").await.is_err());
        assert!(insert_result(&db, 2, "unknown").await.is_err());
        insert(&db, "failed").await;
        insert(&db, "eligible").await;
    }

    async fn insert_result(
        db: &SqlitePool,
        device_id: i64,
        state: &str,
    ) -> Result<i64, sqlx::Error> {
        sqlx::query_scalar("INSERT INTO firmware_attempts (device_id, artifact_sha256, model, starting_version, target_version, state) VALUES (?, 'aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa', 'model', '1', '2', ?) RETURNING id")
            .bind(device_id).bind(state).fetch_one(db).await
    }
}
