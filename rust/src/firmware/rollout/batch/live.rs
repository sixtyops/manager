//! Live-topology wave selection, claiming, and result recording.
//!
//! A CPE may roam to a different AP or site after the rollout froze its
//! membership, so every decision here reads the live `devices` row
//! (`COALESCE(d.site_id, frd.site_id)`, live role, and live parent) instead
//! of the frozen `firmware_rollout_devices.site_id`.

use std::collections::HashMap;

use sqlx::{Row, SqlitePool};

use super::super::{
    Rollout, RolloutError, Status, attempt_needs_proof, load, next_claim_id,
    record_unverified_member, rollout_from, success_is_verified,
};
use super::{MAX_WAVE_CONCURRENCY, WaveCandidate};
use crate::firmware::attempt::Attempt;

// Rank by live role first because a roaming CPE can have a later frozen
// position than its new AP. Check children across sites during a site change.
const SITE_HEADS: &str = "
    WITH live AS (
        SELECT frd.device_id, frd.position, frd.status, frd.attempt_id,
               frd.artifact_sha256, frd.starting_version, frd.target_version,
               COALESCE(d.site_id, frd.site_id) AS site_id,
               LOWER(COALESCE(d.role, frd.kind)) AS role, d.parent_device_id
        FROM firmware_rollout_devices frd LEFT JOIN devices d ON d.id=frd.device_id
        WHERE frd.rollout_id=? AND frd.status!='succeeded'
    ), ranked AS (
        SELECT *, ROW_NUMBER() OVER (
            PARTITION BY site_id
            ORDER BY CASE role WHEN 'cpe' THEN 0 WHEN 'ap' THEN 1 ELSE 2 END, position
        ) AS priority,
        MAX(status!='pending') OVER (PARTITION BY site_id) AS blocked
        FROM live
    )
    SELECT * FROM ranked
    WHERE priority=1 AND blocked=0
      AND device_id NOT IN (SELECT device_id FROM active_firmware_snoozes)
      AND (role!='ap' OR device_id NOT IN (
          SELECT parent_device_id FROM live WHERE role='cpe' AND parent_device_id IS NOT NULL
      ))
    ORDER BY position";

/// Select at most one eligible head per live site.
pub(crate) async fn select_wave_candidates(
    db: &SqlitePool,
    rollout_id: i64,
    max_concurrent: usize,
) -> Result<Vec<WaveCandidate>, RolloutError> {
    if max_concurrent == 0 || max_concurrent > MAX_WAVE_CONCURRENCY {
        return Err(RolloutError::Invalid);
    }
    let rollout = load(db, rollout_id).await?;
    if max_concurrent > 1 && rollout.ramp_ordinal < 2 {
        return Err(RolloutError::Transition);
    }
    if !matches!(rollout.status, Status::Queued | Status::Running) {
        return Err(RolloutError::Transition);
    }
    let active: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM firmware_rollout_devices WHERE rollout_id=? AND status='in_flight'",
    )
    .bind(rollout_id)
    .fetch_one(db)
    .await?;
    let active = usize::try_from(active).unwrap_or(usize::MAX);
    let slots = max_concurrent.saturating_sub(active);
    if slots == 0 {
        return Ok(Vec::new());
    }

    let rows = sqlx::query(SITE_HEADS)
        .bind(rollout_id)
        .fetch_all(db)
        .await?;
    let mut selected = Vec::new();
    for row in rows {
        let site_id: i64 = row.try_get("site_id")?;
        let device_id: i64 = row.try_get("device_id")?;
        let attempt_id: Option<i64> = row.try_get("attempt_id")?;
        if let Some(attempt_id) = attempt_id {
            let attempt = Attempt::load(db, attempt_id).await?;
            if attempt.device_id != device_id {
                return Err(RolloutError::Stale);
            }
            if attempt_needs_proof(attempt.state) {
                continue;
            }
        }
        selected.push(WaveCandidate {
            device_id,
            site_id,
            sha256: row.try_get("artifact_sha256")?,
            starting_version: row.try_get("starting_version")?,
            target_version: row.try_get("target_version")?,
        });
        if selected.len() >= slots {
            break;
        }
    }
    Ok(selected)
}

/// Atomically mark a verified wave of distinct-site heads as `in_flight`.
pub(crate) async fn claim_wave(
    db: &SqlitePool,
    rollout_id: i64,
    max_concurrent: usize,
    candidates: &[WaveCandidate],
) -> Result<Vec<WaveCandidate>, RolloutError> {
    if max_concurrent == 0 || max_concurrent > MAX_WAVE_CONCURRENCY {
        return Err(RolloutError::Invalid);
    }
    if candidates.is_empty() {
        return Ok(Vec::new());
    }
    let mut tx = db.begin_with("BEGIN IMMEDIATE").await?;
    let row = sqlx::query("SELECT * FROM firmware_rollouts WHERE id=?")
        .bind(rollout_id)
        .fetch_one(&mut *tx)
        .await?;
    let rollout = rollout_from(&row)?;
    if !matches!(rollout.status, Status::Queued | Status::Running) {
        return Err(RolloutError::Transition);
    }
    let active: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM firmware_rollout_devices WHERE rollout_id=? AND status='in_flight'",
    )
    .bind(rollout_id)
    .fetch_one(&mut *tx)
    .await?;
    let active = usize::try_from(active).unwrap_or(usize::MAX);
    let slots = max_concurrent.saturating_sub(active);
    let mut claimed = Vec::with_capacity(slots);
    let claim_id = next_claim_id(&mut tx, rollout_id).await?;
    // Recheck all live heads under the write lock before claiming any site.
    let mut heads = HashMap::new();
    for row in sqlx::query(SITE_HEADS)
        .bind(rollout_id)
        .fetch_all(&mut *tx)
        .await?
    {
        heads.insert(
            row.try_get::<i64, _>("device_id")?,
            row.try_get::<i64, _>("site_id")?,
        );
    }
    for candidate in candidates {
        if claimed.len() >= slots {
            break;
        }
        let Some(live_site) = heads.remove(&candidate.device_id) else {
            continue;
        };
        let updated = sqlx::query(
            "UPDATE firmware_rollout_devices \
             SET status='in_flight', claim_id=?, attempt_id=NULL, result_reason=NULL \
             WHERE rollout_id=? AND device_id=? AND status='pending'",
        )
        .bind(claim_id)
        .bind(rollout_id)
        .bind(candidate.device_id)
        .execute(&mut *tx)
        .await?;
        if updated.rows_affected() == 1 {
            let mut claimed_candidate = candidate.clone();
            claimed_candidate.site_id = live_site;
            claimed.push(claimed_candidate);
        }
    }
    if !claimed.is_empty() {
        sqlx::query(
            "UPDATE firmware_rollouts SET status='running', held_device_id=NULL, held_reason=NULL \
             WHERE id=?",
        )
        .bind(rollout_id)
        .execute(&mut *tx)
        .await?;
    }
    tx.commit().await?;
    Ok(claimed)
}

/// Record one wave member's outcome. The member was the site head when
/// `claim_wave` atomically moved it to `in_flight`; a later roam must not
/// wedge it, so only the `in_flight` row for this rollout is required.
pub(crate) async fn record_wave_result(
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
    // A cancelled rollout still records the results of its in-flight members.
    if !matches!(
        rollout.status,
        Status::Running | Status::Held | Status::Cancelled
    ) {
        return Err(RolloutError::Transition);
    }
    let status: String = sqlx::query_scalar(
        "SELECT status FROM firmware_rollout_devices WHERE rollout_id=? AND device_id=?",
    )
    .bind(rollout_id)
    .bind(device_id)
    .fetch_one(&mut *tx)
    .await?;
    if status != "in_flight" {
        return Err(RolloutError::Transition);
    }

    apply_wave_outcome(
        &mut tx, &rollout, rollout_id, device_id, attempt_id, succeeded, reason,
    )
    .await?;
    tx.commit().await?;
    load(db, rollout_id).await
}

async fn apply_wave_outcome(
    conn: &mut sqlx::SqliteConnection,
    rollout: &Rollout,
    rollout_id: i64,
    device_id: i64,
    attempt_id: Option<i64>,
    succeeded: bool,
    reason: Option<&str>,
) -> Result<(), RolloutError> {
    if succeeded {
        if !success_is_verified(conn, rollout_id, device_id, attempt_id).await? {
            record_unverified_member(conn, rollout_id, device_id).await?;
            sqlx::query(
                "UPDATE firmware_rollouts SET status='held', \
                 held_device_id=COALESCE(held_device_id, ?), \
                 held_reason=COALESCE(held_reason, 'unverified_attempt'), \
                 updated_at=strftime('%Y-%m-%dT%H:%M:%fZ','now') \
                 WHERE id=? AND status!='cancelled'",
            )
            .bind(device_id)
            .bind(rollout_id)
            .execute(&mut *conn)
            .await?;
            return Ok(());
        }
        sqlx::query(
            "UPDATE firmware_rollout_devices SET status='succeeded', attempt_id=? \
             WHERE rollout_id=? AND device_id=? AND status='in_flight'",
        )
        .bind(attempt_id)
        .bind(rollout_id)
        .bind(device_id)
        .execute(&mut *conn)
        .await?;
        let remaining: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM firmware_rollout_devices WHERE rollout_id=? AND status!='succeeded'",
        )
        .bind(rollout_id)
        .fetch_one(&mut *conn)
        .await?;
        if remaining == 0 && rollout.status == Status::Running {
            sqlx::query(
                "UPDATE firmware_rollouts SET status='complete', held_device_id=NULL, held_reason=NULL, \
                 updated_at=strftime('%Y-%m-%dT%H:%M:%fZ','now') WHERE id=?",
            )
            .bind(rollout_id)
            .execute(&mut *conn)
            .await?;
        }
    } else {
        sqlx::query(
            "UPDATE firmware_rollout_devices \
             SET status='failed', attempt_id=COALESCE(?, attempt_id), result_reason=? \
             WHERE rollout_id=? AND device_id=? AND status='in_flight'",
        )
        .bind(attempt_id)
        .bind(reason.unwrap_or("failed"))
        .bind(rollout_id)
        .bind(device_id)
        .execute(&mut *conn)
        .await?;
        sqlx::query(
            "UPDATE firmware_rollouts SET status='held', \
             held_device_id=COALESCE(held_device_id, ?), \
             held_reason=COALESCE(held_reason, ?), \
             updated_at=strftime('%Y-%m-%dT%H:%M:%fZ','now') \
             WHERE id=? AND status!='cancelled'",
        )
        .bind(device_id)
        .bind(reason.unwrap_or("failed"))
        .bind(rollout_id)
        .execute(&mut *conn)
        .await?;
    }
    Ok(())
}
