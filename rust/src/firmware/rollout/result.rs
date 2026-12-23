//! Claim numbering and the recorded result of one rollout member.

use sqlx::SqlitePool;

use super::{Rollout, RolloutError, Status, load, rollout_from};
use crate::firmware::attempt::{Attempt, State as AttemptState};

/// Number one claim transaction. A serial step is a wave of one.
pub(super) async fn next_claim_id(
    tx: &mut sqlx::SqliteConnection,
    rollout_id: i64,
) -> Result<i64, RolloutError> {
    Ok(sqlx::query_scalar(
        "SELECT COALESCE(MAX(claim_id), 0) + 1 FROM firmware_rollout_devices WHERE rollout_id=?",
    )
    .bind(rollout_id)
    .fetch_one(tx)
    .await?)
}

/// Record a reported success that has no matching verified attempt. The member
/// stays in flight, so resume cannot retry it. Never link the unrelated attempt.
pub(super) async fn record_unverified_member(
    tx: &mut sqlx::SqliteConnection,
    rollout_id: i64,
    device_id: i64,
) -> Result<(), RolloutError> {
    sqlx::query(
        "UPDATE firmware_rollout_devices SET result_reason='unverified_attempt' \
         WHERE rollout_id=? AND device_id=?",
    )
    .bind(rollout_id)
    .bind(device_id)
    .execute(tx)
    .await?;
    Ok(())
}

pub(super) async fn success_is_verified(
    tx: &mut sqlx::SqliteConnection,
    rollout_id: i64,
    device_id: i64,
    attempt_id: Option<i64>,
) -> Result<bool, RolloutError> {
    let member_status: String = sqlx::query_scalar(
        "SELECT status FROM firmware_rollout_devices WHERE rollout_id=? AND device_id=?",
    )
    .bind(rollout_id)
    .bind(device_id)
    .fetch_one(&mut *tx)
    .await?;
    let attempt = if let Some(attempt_id) = attempt_id {
        sqlx::query("SELECT * FROM firmware_attempts WHERE id=?")
            .bind(attempt_id)
            .fetch_optional(&mut *tx)
            .await?
            .map(Attempt::try_from)
            .transpose()?
    } else {
        None
    };
    Ok(member_status == "in_flight"
        && attempt.is_some_and(|attempt| {
            attempt.device_id == device_id && attempt.state == AttemptState::Succeeded
        }))
}

/// Record the head device's B7a attempt outcome. First failure holds. A
/// cancelled rollout records its in-flight member and stays cancelled.
pub(super) async fn record_result(
    db: &SqlitePool,
    rollout_id: i64,
    device_id: i64,
    attempt_id: Option<i64>,
    succeeded: bool,
    reason: Option<&str>,
) -> Result<Rollout, RolloutError> {
    let mut tx = db.begin_with("BEGIN IMMEDIATE").await?;
    let row = sqlx::query("SELECT * FROM firmware_rollouts WHERE id=?")
        .bind(rollout_id)
        .fetch_one(&mut *tx)
        .await?;
    let rollout = rollout_from(&row)?;
    let cancelled = rollout.status == Status::Cancelled;
    if !cancelled && !matches!(rollout.status, Status::Running | Status::Held) {
        return Err(RolloutError::Transition);
    }
    let head_pos: Option<i64> = sqlx::query_scalar(
        "SELECT MIN(position) FROM firmware_rollout_devices WHERE rollout_id=? AND status!='succeeded'",
    )
    .bind(rollout_id)
    .fetch_one(&mut *tx)
    .await?;
    let (position, status): (i64, String) = sqlx::query_as(
        "SELECT position, status FROM firmware_rollout_devices WHERE rollout_id=? AND device_id=?",
    )
    .bind(rollout_id)
    .bind(device_id)
    .fetch_one(&mut *tx)
    .await?;
    if Some(position) != head_pos {
        return Err(RolloutError::Stale);
    }
    if cancelled && status != "in_flight" {
        return Err(RolloutError::Transition);
    }
    if succeeded {
        if !success_is_verified(&mut tx, rollout_id, device_id, attempt_id).await? {
            record_unverified_member(&mut tx, rollout_id, device_id).await?;
            sqlx::query(
                "UPDATE firmware_rollouts SET status='held', held_device_id=?, held_reason='unverified_attempt', \
                 updated_at=strftime('%Y-%m-%dT%H:%M:%fZ','now') WHERE id=? AND status!='cancelled'",
            )
            .bind(device_id)
            .bind(rollout_id)
            .execute(&mut *tx)
            .await?;
            tx.commit().await?;
            return load(db, rollout_id).await;
        }
        sqlx::query(
            "UPDATE firmware_rollout_devices SET status='succeeded', attempt_id=? WHERE rollout_id=? AND device_id=?",
        )
        .bind(attempt_id)
        .bind(rollout_id)
        .bind(device_id)
        .execute(&mut *tx)
        .await?;
        let remaining: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM firmware_rollout_devices WHERE rollout_id=? AND status!='succeeded'",
        )
        .bind(rollout_id)
        .fetch_one(&mut *tx)
        .await?;
        let status = if remaining == 0 {
            "complete"
        } else {
            "running"
        };
        sqlx::query(
            "UPDATE firmware_rollouts SET status=?, held_device_id=NULL, held_reason=NULL, \
             updated_at=strftime('%Y-%m-%dT%H:%M:%fZ','now') WHERE id=? AND status!='cancelled'",
        )
        .bind(status)
        .bind(rollout_id)
        .execute(&mut *tx)
        .await?;
    } else {
        sqlx::query(
            "UPDATE firmware_rollout_devices \
             SET status='failed', attempt_id=COALESCE(?, attempt_id), result_reason=? \
             WHERE rollout_id=? AND device_id=?",
        )
        .bind(attempt_id)
        .bind(reason.unwrap_or("failed"))
        .bind(rollout_id)
        .bind(device_id)
        .execute(&mut *tx)
        .await?;
        sqlx::query(
            "UPDATE firmware_rollouts SET status='held', held_device_id=?, held_reason=?, \
             updated_at=strftime('%Y-%m-%dT%H:%M:%fZ','now') WHERE id=? AND status!='cancelled'",
        )
        .bind(device_id)
        .bind(reason.unwrap_or("failed"))
        .bind(rollout_id)
        .execute(&mut *tx)
        .await?;
    }
    tx.commit().await?;
    load(db, rollout_id).await
}
