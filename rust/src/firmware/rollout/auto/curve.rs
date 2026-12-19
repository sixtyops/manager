use super::{Error, Plan, schedule};
use crate::firmware::concurrency::{
    LINEAR_CONCURRENCY_KEY, MAX_WAVE_CONCURRENCY, parse_linear_limit,
};
use jiff::Timestamp;
use sqlx::SqliteConnection;
use std::collections::{BTreeMap, HashSet};

const LIMITS: [usize; 5] = [1, 2, 5, 15, 50];

pub(super) async fn window(
    conn: &mut SqliteConnection,
) -> Result<schedule::ScheduledWindow, schedule::ScheduleError> {
    let current =
        schedule::resolve_next(&mut *conn, Timestamp::now().as_millisecond(), None).await?;
    // A finished batch or a cancelled write consumes the window, even after a restart.
    let used = sqlx::query_scalar::<_, bool>(
        "SELECT EXISTS(SELECT 1 FROM firmware_rollouts r
         WHERE scheduled=1 AND start_utc_ms < ? AND cutoff_utc_ms > ?
         AND (status='complete' OR (status='cancelled' AND EXISTS (
             SELECT 1 FROM firmware_rollout_devices d WHERE d.rollout_id=r.id
             AND (d.attempt_id IS NOT NULL OR d.status!='pending')))))",
    )
    .bind(current.window_end_utc_ms)
    .bind(current.start_utc_ms)
    .fetch_one(&mut *conn)
    .await
    .map_err(|_| schedule::ScheduleError::Invalid)?;
    if used
        && !super::has_unresolved_failure(conn, &current.window_key)
            .await
            .map_err(|_| schedule::ScheduleError::Invalid)?
    {
        return schedule::resolve_next(conn, current.window_end_utc_ms, None).await;
    }
    Ok(current)
}

/// Apply the minute ramp for the least-tested selected artifact.
/// Only completed verified windows count. Downloads, pins and failed windows do not.
pub(super) async fn ramp(
    conn: &mut SqliteConnection,
    plan: &Plan,
    window: &mut schedule::ScheduledWindow,
) -> Result<(), Error> {
    let curve = &plan.curve;
    if let Some(windows) = curve.order[..curve.planned]
        .iter()
        .map(|&release| curve.stages[release])
        .min()
    {
        let ordinal = i64::try_from(windows).map_err(|_| Error::Incompatible)? + 1;
        let now = Timestamp::now().as_millisecond();
        schedule::apply_ramp(&mut *conn, window, ordinal, now)
            .await
            .map_err(|e| Error::Conflict(e.message()))?;
    }
    // A queued rollout keeps the cutoff it was created with, across refresh and restart.
    let persisted: Option<i64> = sqlx::query_scalar(
        "SELECT cutoff_utc_ms FROM firmware_rollouts WHERE window_key=? AND scheduled=1
         AND status IN ('queued','running','held')",
    )
    .bind(&window.window_key)
    .fetch_optional(conn)
    .await?;
    if let Some(cutoff) = persisted {
        window.cutoff_utc_ms = cutoff;
    }
    Ok(())
}

#[derive(Default, serde::Serialize)]
pub(super) struct Curve {
    preset: String,
    stages: Vec<usize>,
    order: Vec<usize>,
    planned: usize,
}

impl Curve {
    pub(super) fn block_window(&mut self) {
        self.planned = 0;
    }

    pub(super) async fn requested_concurrency(
        &self,
        conn: &mut SqliteConnection,
    ) -> Result<usize, Error> {
        match self.preset.as_str() {
            "linear" => {
                let limit: Option<String> =
                    sqlx::query_scalar("SELECT value FROM settings WHERE key=?")
                        .bind(LINEAR_CONCURRENCY_KEY)
                        .fetch_optional(conn)
                        .await?;
                Ok(limit.as_deref().and_then(parse_linear_limit).unwrap_or(1))
            }
            "exponential" => {
                // The least-tested release limits the request. Batch size is a separate budget.
                let stage = self.stages.iter().copied().min().unwrap_or(0);
                Ok((1 << stage.min(4)).min(MAX_WAVE_CONCURRENCY))
            }
            "all" => Ok(MAX_WAVE_CONCURRENCY),
            _ => Err(Error::Conflict("Check the rollout curve.")),
        }
    }

    fn prefix(&self) -> Result<usize, Error> {
        match self.preset.as_str() {
            "linear" => Ok(self.order.len().min(5)),
            "all" => Ok(self.order.len()),
            "exponential" => {
                let mut used = vec![0; self.stages.len()];
                for (position, &release) in self.order.iter().enumerate() {
                    let stage = self.stages[release];
                    if LIMITS
                        .get(stage)
                        .is_some_and(|limit| used[release] >= *limit)
                    {
                        return Ok(position);
                    }
                    used[release] += 1;
                }
                Ok(self.order.len())
            }
            _ => Err(Error::Conflict("Check the rollout curve.")),
        }
    }
}

pub(super) async fn select(
    conn: &mut SqliteConnection,
    plan: &mut Plan,
    start: i64,
) -> Result<HashSet<i64>, Error> {
    let curve = &mut plan.curve;
    curve.preset =
        sqlx::query_scalar("SELECT value FROM settings WHERE key='firmware_rollout_curve'")
            .fetch_optional(&mut *conn)
            .await?
            .unwrap_or_else(|| "exponential".into());
    let mut releases = BTreeMap::new();
    for member in &plan.members {
        let key = (&member.family, &member.sha256);
        let index = match releases.entry(key) {
            std::collections::btree_map::Entry::Occupied(e) => *e.get(),
            std::collections::btree_map::Entry::Vacant(e) => {
                let windows: i64 = sqlx::query_scalar(
                    "SELECT count(DISTINCT r.window_key)
                     FROM firmware_rollout_devices d
                     JOIN firmware_rollouts r ON r.id=d.rollout_id
                     JOIN firmware_attempts a ON a.id=d.attempt_id AND a.device_id=d.device_id
                        AND a.artifact_sha256=d.artifact_sha256 AND a.target_version=d.target_version
                     WHERE d.family=? AND d.artifact_sha256=? AND r.scheduled=1
                       AND r.status='complete' AND r.cutoff_utc_ms<=?
                       AND d.status='succeeded' AND a.state='succeeded' AND a.outcome='verified'",
                ).bind(&member.family).bind(&member.sha256).bind(start).fetch_one(&mut *conn).await?;
                let index = curve.stages.len();
                curve
                    .stages
                    .push(usize::try_from(windows).map_err(|_| Error::Incompatible)?);
                e.insert(index);
                index
            }
        };
        curve.order.push(index);
    }
    curve.planned = curve.prefix()?;
    plan.members.truncate(curve.planned);
    let selected: HashSet<_> = plan
        .members
        .iter()
        .map(|t| (&t.sha256, &t.model, &t.starting_version))
        .collect();
    plan.approvals
        .retain(|(sha, model, version), _| selected.contains(&(sha, model, version)));
    Ok(plan.members.iter().map(|t| t.device_id).collect())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn automatic_concurrency_requests_do_not_use_linear_settings_or_batch_size() {
        let mut conn = sqlx::SqlitePool::connect("sqlite::memory:")
            .await
            .unwrap()
            .acquire()
            .await
            .unwrap();
        sqlx::raw_sql(
            "CREATE TABLE settings (key TEXT PRIMARY KEY, value TEXT);
             INSERT INTO settings VALUES('firmware_linear_concurrency','12')",
        )
        .execute(&mut *conn)
        .await
        .unwrap();
        let mut curve = Curve {
            preset: "exponential".into(),
            ..Curve::default()
        };
        for (stage, requested) in [1, 2, 4, 8, 16, 16].into_iter().enumerate() {
            curve.stages = vec![stage + 1, stage];
            assert_eq!(
                curve.requested_concurrency(&mut conn).await.unwrap(),
                requested
            );
        }
        curve.preset = "all".into();
        assert_eq!(curve.requested_concurrency(&mut conn).await.unwrap(), 16);
        curve.preset = "linear".into();
        sqlx::query("UPDATE settings SET value='17'")
            .execute(&mut *conn)
            .await
            .unwrap();
        assert_eq!(curve.requested_concurrency(&mut conn).await.unwrap(), 1);
    }

    #[test]
    fn budgets_follow_the_artifact_and_never_skip_a_blocked_member() {
        let mut curve = Curve {
            preset: "exponential".into(),
            order: vec![0; 80],
            ..Curve::default()
        };
        for (stage, expected) in [1, 2, 5, 15, 50, 80].into_iter().enumerate() {
            curve.stages = vec![stage];
            assert_eq!(curve.prefix().unwrap(), expected);
        }
        curve.order = vec![0, 1, 1, 0, 0, 0];
        curve.stages = vec![5, 0];
        assert_eq!(curve.prefix().unwrap(), 2);
        curve.preset = "linear".into();
        assert_eq!(curve.prefix().unwrap(), 5);
        curve.preset = "all".into();
        assert_eq!(curve.prefix().unwrap(), 6);
        curve.preset = "unknown".into();
        assert!(curve.prefix().is_err());
    }
}
