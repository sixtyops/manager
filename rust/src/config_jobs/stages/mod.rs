// used by B8c part 2
#![cfg_attr(not(test), allow(dead_code))]

use sqlx::{SqliteConnection, SqlitePool};

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum StageState {
    ApPending,
    ApApplying,
    ApVerifying,
    ApPassed,
    SitePending,
    SiteApplying,
    SiteVerifying,
    SitePassed,
    FleetPending,
    FleetApplying,
    FleetVerifying,
    Held,
    Paused,
    RollbackPending,
    RollbackVerifying,
    Complete,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct Stage {
    pub(crate) job_id: i64,
    pub(crate) state: StageState,
    pub(crate) targets_json: String,
    pub(crate) snapshot_ref: Option<String>,
}

impl StageState {
    pub(crate) const fn as_str(self) -> &'static str {
        match self {
            Self::ApPending => "ap_pending",
            Self::ApApplying => "ap_applying",
            Self::ApVerifying => "ap_verifying",
            Self::ApPassed => "ap_passed",
            Self::SitePending => "site_pending",
            Self::SiteApplying => "site_applying",
            Self::SiteVerifying => "site_verifying",
            Self::SitePassed => "site_passed",
            Self::FleetPending => "fleet_pending",
            Self::FleetApplying => "fleet_applying",
            Self::FleetVerifying => "fleet_verifying",
            Self::Held => "held",
            Self::Paused => "paused",
            Self::RollbackPending => "rollback_pending",
            Self::RollbackVerifying => "rollback_verifying",
            Self::Complete => "complete",
        }
    }
    pub(crate) fn parse(value: &str) -> Result<Self, Error> {
        match value {
            "ap_pending" => Ok(Self::ApPending),
            "ap_applying" => Ok(Self::ApApplying),
            "ap_verifying" => Ok(Self::ApVerifying),
            "ap_passed" => Ok(Self::ApPassed),
            "site_pending" => Ok(Self::SitePending),
            "site_applying" => Ok(Self::SiteApplying),
            "site_verifying" => Ok(Self::SiteVerifying),
            "site_passed" => Ok(Self::SitePassed),
            "fleet_pending" => Ok(Self::FleetPending),
            "fleet_applying" => Ok(Self::FleetApplying),
            "fleet_verifying" => Ok(Self::FleetVerifying),
            "held" => Ok(Self::Held),
            "paused" => Ok(Self::Paused),
            "rollback_pending" => Ok(Self::RollbackPending),
            "rollback_verifying" => Ok(Self::RollbackVerifying),
            "complete" => Ok(Self::Complete),
            _ => Err(Error::InvalidState),
        }
    }
    pub(crate) fn can_transition(self, next: Self) -> bool {
        if self == Self::Held {
            return false;
        }
        matches!(
            (self, next),
            (Self::ApPending, Self::ApApplying)
                | (Self::ApApplying, Self::ApVerifying)
                | (Self::ApVerifying, Self::ApPassed)
                | (Self::ApPassed, Self::SitePending)
                | (Self::SitePending, Self::SiteApplying)
                | (Self::SiteApplying, Self::SiteVerifying)
                | (Self::SiteVerifying, Self::SitePassed)
                | (Self::SitePassed, Self::FleetPending)
                | (Self::FleetPending, Self::FleetApplying)
                | (Self::FleetApplying, Self::FleetVerifying)
                | (Self::FleetVerifying, Self::Complete)
                | (Self::ApApplying | Self::ApVerifying, Self::RollbackPending)
                | (Self::RollbackPending, Self::RollbackVerifying)
                | (Self::RollbackVerifying | _, Self::Held)
                | (_, Self::Paused)
                | (Self::Paused, _)
        )
    }
}

#[derive(Debug, thiserror::Error)]
pub(crate) enum Error {
    #[error("Stage transition is not allowed.")]
    Transition,
    #[error("Stage state is invalid.")]
    InvalidState,
    #[error(transparent)]
    Database(#[from] sqlx::Error),
}

pub(crate) async fn load(pool: &SqlitePool, job_id: i64) -> Result<Stage, Error> {
    let row = sqlx::query_as::<_, (String, String, Option<String>)>(
        "SELECT state, stage_targets_json, snapshot_ref FROM config_job_stages WHERE job_id = ?",
    )
    .bind(job_id)
    .fetch_one(pool)
    .await?;
    Ok(Stage {
        job_id,
        state: StageState::parse(&row.0)?,
        targets_json: row.1,
        snapshot_ref: row.2,
    })
}

pub(crate) async fn list_active(pool: &SqlitePool) -> Result<Vec<Stage>, Error> {
    let rows = sqlx::query_as::<_, (i64, String, String, Option<String>)>(
        "SELECT job_id, state, stage_targets_json, snapshot_ref FROM config_job_stages WHERE state NOT IN ('held', 'complete') ORDER BY job_id",
    ).fetch_all(pool).await?;
    rows.into_iter()
        .map(|row| {
            Ok(Stage {
                job_id: row.0,
                state: StageState::parse(&row.1)?,
                targets_json: row.2,
                snapshot_ref: row.3,
            })
        })
        .collect()
}

pub(crate) async fn create(
    pool: &SqlitePool,
    job_id: i64,
    targets_json: &str,
    snapshot_ref: Option<&str>,
) -> Result<(), Error> {
    sqlx::query("INSERT INTO config_job_stages (job_id, state, stage_targets_json, snapshot_ref, updated_at) VALUES (?, 'ap_pending', ?, ?, CAST(unixepoch('subsec') * 1000 AS INTEGER))")
        .bind(job_id).bind(targets_json).bind(snapshot_ref).execute(pool).await?;
    Ok(())
}

pub(crate) async fn transition(
    pool: &SqlitePool,
    job_id: i64,
    next: StageState,
    detail: &str,
) -> Result<(), Error> {
    let mut tx = pool.begin().await?;
    let current: String =
        sqlx::query_scalar("SELECT state FROM config_job_stages WHERE job_id = ?")
            .bind(job_id)
            .fetch_one(&mut *tx)
            .await?;
    let current = StageState::parse(&current)?;
    if !current.can_transition(next) {
        return Err(Error::Transition);
    }
    persist(&mut tx, job_id, current, next, detail).await?;
    tx.commit().await?;
    Ok(())
}

async fn persist(
    conn: &mut SqliteConnection,
    job: i64,
    from: StageState,
    to: StageState,
    detail: &str,
) -> Result<(), Error> {
    sqlx::query("UPDATE config_job_stages SET state = ?, updated_at = CAST(unixepoch('subsec') * 1000 AS INTEGER) WHERE job_id = ? AND state = ?")
        .bind(to.as_str()).bind(job).bind(from.as_str()).execute(&mut *conn).await?;
    sqlx::query("INSERT INTO config_stage_events (job_id, from_state, to_state, detail, at) VALUES (?, ?, ?, ?, CAST(unixepoch('subsec') * 1000 AS INTEGER))")
        .bind(job).bind(from.as_str()).bind(to.as_str()).bind(detail).execute(&mut *conn).await?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use sqlx::sqlite::SqlitePoolOptions;

    #[test]
    fn transitions_follow_stage_order_and_reject_skips() {
        assert!(StageState::ApPending.can_transition(StageState::ApApplying));
        assert!(StageState::ApVerifying.can_transition(StageState::ApPassed));
        assert!(StageState::ApPassed.can_transition(StageState::SitePending));
        assert!(!StageState::ApApplying.can_transition(StageState::SitePending));
        assert!(!StageState::FleetPending.can_transition(StageState::Complete));
    }

    #[test]
    fn held_is_sticky_and_recovery_states_are_ordered() {
        assert!(!StageState::Held.can_transition(StageState::ApPending));
        assert!(StageState::RollbackPending.can_transition(StageState::RollbackVerifying));
        assert!(StageState::RollbackVerifying.can_transition(StageState::Held));
    }

    async fn database() -> SqlitePool {
        let pool = SqlitePoolOptions::new()
            .max_connections(1)
            .connect("sqlite::memory:")
            .await
            .unwrap();
        sqlx::migrate!().run(&pool).await.unwrap();
        pool
    }

    #[tokio::test]
    async fn transition_and_event_commit_or_roll_back_together() {
        let pool = database().await;
        sqlx::raw_sql("INSERT INTO sites (id, name) VALUES (1, 'test'); INSERT INTO queue_jobs VALUES (1, 'k', '1', 'queued', 1, 1); INSERT INTO config_job_admission (job_id, actor_id, actor, request_id, intent_digest, intent_json, target_ids) VALUES (1, 1, 'test', 'r1', X'01', '{}', '[]');")
            .execute(&pool).await.unwrap();
        // A failed event insert aborts the transaction with the state update.
        sqlx::query("INSERT INTO config_job_stages (job_id, state, stage_targets_json, snapshot_ref, updated_at) VALUES (1, 'ap_pending', '[]', NULL, 1)")
            .execute(&pool)
            .await
            .unwrap();
        sqlx::raw_sql("CREATE TRIGGER reject_stage_event BEFORE INSERT ON config_stage_events BEGIN SELECT RAISE(ABORT, 'rejected'); END;")
            .execute(&pool).await.unwrap();
        assert!(
            transition(&pool, 1, StageState::ApApplying, "apply")
                .await
                .is_err()
        );
        let stage = load(&pool, 1).await.unwrap();
        assert_eq!(stage.state, StageState::ApPending);
        let events: i64 = sqlx::query_scalar("SELECT count(*) FROM config_stage_events")
            .fetch_one(&pool)
            .await
            .unwrap();
        assert_eq!(events, 0);
    }

    #[tokio::test]
    async fn reloads_active_states_and_lists_only_active_jobs() {
        let pool = database().await;
        sqlx::raw_sql("INSERT INTO sites (id, name) VALUES (1, 'test'); INSERT INTO queue_jobs VALUES (1, 'k1', '1', 'queued', 1, 1), (2, 'k2', '1', 'queued', 1, 1); INSERT INTO config_job_admission (job_id, actor_id, actor, request_id, intent_digest, intent_json, target_ids) VALUES (1, 1, 'test', 'r1', X'01', '{}', '[]'), (2, 1, 'test', 'r2', X'02', '{}', '[]');")
            .execute(&pool).await.unwrap();
        create(&pool, 1, "[]", None).await.unwrap();
        create(&pool, 2, "[]", None).await.unwrap();
        sqlx::query("UPDATE config_job_stages SET state = 'paused' WHERE job_id = 1")
            .execute(&pool)
            .await
            .unwrap();
        sqlx::query("UPDATE config_job_stages SET state = 'held' WHERE job_id = 2")
            .execute(&pool)
            .await
            .unwrap();
        assert_eq!(load(&pool, 1).await.unwrap().state, StageState::Paused);
        assert_eq!(list_active(&pool).await.unwrap().len(), 1);
    }
}
