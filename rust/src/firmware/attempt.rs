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
    #[cfg(test)]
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
