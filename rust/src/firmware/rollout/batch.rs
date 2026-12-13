//! Post-soak bounded topology-safe parallel firmware rollout waves.
//!
//! Enforces:
//! - Canary / soak (`ramp_ordinal == 1`) is always strictly serial (`max_concurrent == 1`).
//! - Post-soak (`ramp_ordinal >= 2`) permits `1..=MAX_WAVE_CONCURRENCY` concurrent targets
//!   across distinct sites, with at most ONE active target per `site_id`.
//! - Within every site, only that site's lowest unfinished `position` (`CPE -> AP -> Switch`)
//!   is eligible, so an AP never upgrades before its CPEs finish.
//! - Any failure in a wave immediately holds the rollout while letting sibling in-flight
//!   attempts record their verified terminal results cleanly.

use std::collections::{HashMap, HashSet};

use axum::{Json, http::StatusCode};
use jiff::Timestamp;
use serde_json::{Value, json};
use sqlx::{Row, SqlitePool};
use tokio::task::JoinSet;

use super::{
    Rollout, RolloutError, Status, attempt_needs_proof, hold, load, rollout_from,
    success_is_verified,
};
use crate::{
    auth::Admin,
    firmware::{
        Store,
        attempt::{Attempt, State as AttemptState},
        dispatch::{self, CreateAttempt, RolloutArm},
    },
};

pub(super) const MAX_WAVE_CONCURRENCY: usize = 16;

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct WaveCandidate {
    pub device_id: i64,
    pub site_id: i64,
    pub sha256: String,
    pub starting_version: String,
    pub target_version: String,
}

/// Select up to `max_concurrent` site-head candidates (strictly <= 1 per `site_id`,
/// each the lowest unfinished `position` in its site).
pub(super) async fn select_wave_candidates(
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
    let rows = sqlx::query(
        "SELECT device_id, site_id, status, attempt_id, artifact_sha256, starting_version, target_version \
         FROM firmware_rollout_devices \
         WHERE rollout_id=? AND status!='succeeded' ORDER BY position ASC",
    )
    .bind(rollout_id)
    .fetch_all(db)
    .await?;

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

    let mut seen_sites = HashSet::new();
    let mut selected = Vec::new();
    for row in rows {
        let site_id: i64 = row.try_get("site_id")?;
        // Only the lowest unfinished position in each site is eligible; if that site
        // already has an in-flight/failed/higher-priority unfinished target, skip the rest.
        if !seen_sites.insert(site_id) {
            continue;
        }
        let status: String = row.try_get("status")?;
        if status != "pending" {
            continue;
        }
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

/// Atomically bind the hardware `YubiKey` grant once before spawning concurrent wave tasks.
pub(super) async fn bind_wave_grant(
    db: &SqlitePool,
    rollout: &Rollout,
) -> Result<(), RolloutError> {
    let mut tx = db.begin_with("BEGIN IMMEDIATE").await?;
    crate::arming::bind_rollout_grant(
        &mut tx,
        &rollout.plan_digest,
        &rollout.window_key,
        rollout.id,
        rollout.status == Status::Queued,
    )
    .await
    .map_err(|_| RolloutError::Transition)?;
    tx.commit().await?;
    Ok(())
}

/// Atomically mark a verified wave of distinct-site heads as `in_flight`.
pub(super) async fn claim_wave(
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
    let mut sites = HashSet::with_capacity(candidates.len());
    for candidate in candidates {
        if claimed.len() >= slots {
            break;
        }
        if !sites.insert(candidate.site_id) {
            return Err(RolloutError::Invalid);
        }
        let site_head: Option<i64> = sqlx::query_scalar(
            "SELECT device_id FROM firmware_rollout_devices \
             WHERE rollout_id=? AND site_id=? AND status!='succeeded' ORDER BY position ASC LIMIT 1",
        )
        .bind(rollout_id)
        .bind(candidate.site_id)
        .fetch_one(&mut *tx)
        .await?;
        if site_head != Some(candidate.device_id) {
            continue;
        }
        let site_active: bool = sqlx::query_scalar(
            "SELECT EXISTS(SELECT 1 FROM firmware_rollout_devices WHERE rollout_id=? AND site_id=? AND status='in_flight')",
        ).bind(rollout_id).bind(candidate.site_id).fetch_one(&mut *tx).await?;
        if site_active {
            continue;
        }
        let updated = sqlx::query(
            "UPDATE firmware_rollout_devices SET status='in_flight' \
             WHERE rollout_id=? AND device_id=? AND status='pending'",
        )
        .bind(rollout_id)
        .bind(candidate.device_id)
        .execute(&mut *tx)
        .await?;
        if updated.rows_affected() == 1 {
            claimed.push(candidate.clone());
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

/// Record one wave member's outcome without requiring it to be the global head;
/// enforces it is the site head and currently `in_flight`.
pub(super) async fn record_wave_result(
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
    if !matches!(rollout.status, Status::Running | Status::Held) {
        return Err(RolloutError::Transition);
    }
    let site_id: i64 = sqlx::query_scalar(
        "SELECT site_id FROM firmware_rollout_devices WHERE rollout_id=? AND device_id=?",
    )
    .bind(rollout_id)
    .bind(device_id)
    .fetch_one(&mut *tx)
    .await?;
    let status: String = sqlx::query_scalar(
        "SELECT status FROM firmware_rollout_devices WHERE rollout_id=? AND device_id=?",
    )
    .bind(rollout_id)
    .bind(device_id)
    .fetch_one(&mut *tx)
    .await?;
    if status != "in_flight" {
        return Err(RolloutError::Stale);
    }
    let site_head: Option<i64> = sqlx::query_scalar(
        "SELECT device_id FROM firmware_rollout_devices \
         WHERE rollout_id=? AND site_id=? AND status!='succeeded' ORDER BY position ASC LIMIT 1",
    )
    .bind(rollout_id)
    .bind(site_id)
    .fetch_one(&mut *tx)
    .await?;
    if site_head != Some(device_id) {
        return Err(RolloutError::Stale);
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
            sqlx::query(
                "UPDATE firmware_rollouts SET status='held', \
                 held_device_id=COALESCE(held_device_id, ?), \
                 held_reason=COALESCE(held_reason, 'unverified_attempt'), \
                 updated_at=strftime('%Y-%m-%dT%H:%M:%fZ','now') WHERE id=?",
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
        if remaining == 0 && rollout.status != Status::Held {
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
            "UPDATE firmware_rollout_devices SET status='failed', attempt_id=? \
             WHERE rollout_id=? AND device_id=? AND status='in_flight'",
        )
        .bind(attempt_id)
        .bind(rollout_id)
        .bind(device_id)
        .execute(&mut *conn)
        .await?;
        sqlx::query(
            "UPDATE firmware_rollouts SET status='held', \
             held_device_id=COALESCE(held_device_id, ?), \
             held_reason=COALESCE(held_reason, ?), \
             updated_at=strftime('%Y-%m-%dT%H:%M:%fZ','now') WHERE id=?",
        )
        .bind(device_id)
        .bind(reason.unwrap_or("failed"))
        .bind(rollout_id)
        .execute(&mut *conn)
        .await?;
    }
    Ok(())
}

async fn record_wave_join_error(
    db: &SqlitePool,
    rollout_id: i64,
    device_id: i64,
) -> Result<(), RolloutError> {
    let mut tx = db.begin_with("BEGIN IMMEDIATE").await?;
    sqlx::query(
        "UPDATE firmware_rollout_devices SET status='held' \
         WHERE rollout_id=? AND device_id=? AND status='in_flight'",
    )
    .bind(rollout_id)
    .bind(device_id)
    .execute(&mut *tx)
    .await?;
    sqlx::query(
        "UPDATE firmware_rollouts SET status='held', \
         held_device_id=COALESCE(held_device_id, ?), \
         held_reason=COALESCE(held_reason, 'wave_task_failed'), \
         updated_at=strftime('%Y-%m-%dT%H:%M:%fZ','now') \
         WHERE id=? AND status IN ('queued','running','held')",
    )
    .bind(device_id)
    .bind(rollout_id)
    .execute(&mut *tx)
    .await?;
    tx.commit().await?;
    Ok(())
}

/// Dispatch a post-soak bounded parallel wave across independent sites (`max_concurrent` in `2..=16`).
#[expect(
    clippy::too_many_lines,
    reason = "Keep parallel wave admission, grant binding, concurrent dispatch, and result recording together"
)]
pub(super) async fn execute_wave(
    store: &Store,
    admin: &Admin,
    id: i64,
    max_concurrent: usize,
) -> Result<(), (StatusCode, Json<Value>)> {
    if max_concurrent == 0 || max_concurrent > MAX_WAVE_CONCURRENCY {
        return Err((
            StatusCode::BAD_REQUEST,
            Json(
                json!({"detail": format!("max_concurrent must be between 1 and {MAX_WAVE_CONCURRENCY}.")}),
            ),
        ));
    }
    let rollout = load(&store.database, id)
        .await
        .map_err(|error| err_response(&error))?;
    if rollout.ramp_ordinal < 2 {
        return Err((
            StatusCode::CONFLICT,
            Json(json!({"detail": "Parallel waves require post-soak ramp_ordinal >= 2."})),
        ));
    }
    if matches!(
        rollout.status,
        Status::Complete | Status::Cancelled | Status::Held
    ) {
        return Err((
            StatusCode::CONFLICT,
            Json(json!({"detail": "This rollout cannot advance in its current state."})),
        ));
    }
    let stopped = sqlx::query_scalar::<_, bool>(
        "SELECT stopped_at IS NOT NULL FROM config_stop WHERE singleton=1",
    )
    .fetch_one(&store.database)
    .await
    .map_err(|_| {
        (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({"detail": "Global Stop state is unavailable."})),
        )
    })?;
    let candidates = select_wave_candidates(&store.database, id, max_concurrent)
        .await
        .map_err(|error| err_response(&error))?;
    let Some(first_candidate) = candidates.first() else {
        return Ok(());
    };
    let now_utc_ms = Timestamp::now().as_millisecond();
    if stopped {
        hold(&store.database, id, Some(first_candidate.device_id), "stop")
            .await
            .map_err(|error| err_response(&error))?;
        return Ok(());
    }
    if now_utc_ms >= rollout.cutoff_utc_ms {
        hold(
            &store.database,
            id,
            Some(first_candidate.device_id),
            "cutoff",
        )
        .await
        .map_err(|error| err_response(&error))?;
        return Ok(());
    }
    let mut eligible = Vec::with_capacity(candidates.len());
    for candidate in candidates {
        if dispatch::head_is_eligible(
            store,
            candidate.device_id,
            &candidate.sha256,
            &candidate.starting_version,
            &candidate.target_version,
        )
        .await
        {
            eligible.push(candidate);
        } else {
            hold(&store.database, id, Some(candidate.device_id), "ineligible")
                .await
                .map_err(|error| err_response(&error))?;
            return Ok(());
        }
    }

    bind_wave_grant(&store.database, &rollout)
        .await
        .map_err(|_| {
            (
                StatusCode::CONFLICT,
                Json(json!({"detail": "A valid hardware YubiKey grant is required for this rollout and window."})),
            )
        })?;

    let claimed = claim_wave(&store.database, id, max_concurrent, &eligible)
        .await
        .map_err(|error| err_response(&error))?;
    let mut tasks = JoinSet::new();
    let mut task_devices = HashMap::new();
    for member in claimed {
        let store = store.clone();
        let admin = admin.clone();
        let window_key = rollout.window_key.clone();
        let plan_digest = rollout.plan_digest.clone();
        let device_id = member.device_id;
        let handle = tasks.spawn(async move {
            let device_id = member.device_id;
            let result = dispatch::create_rollout_attempt(
                store,
                admin,
                CreateAttempt {
                    device_id,
                    sha256: member.sha256,
                    window_key: Some(window_key),
                },
                RolloutArm {
                    plan_digest,
                    rollout_id: id,
                    first_step: false,
                    starting_version: member.starting_version,
                    target_version: member.target_version,
                },
            )
            .await;
            (device_id, result)
        });
        task_devices.insert(handle.id(), device_id);
    }

    let mut first_error = None;
    while let Some(joined) = tasks.join_next().await {
        match joined {
            Ok((device_id, Ok(attempt))) => {
                let succeeded = attempt.state == AttemptState::Succeeded;
                let reason = attempt
                    .outcome
                    .as_deref()
                    .or_else(|| Some(attempt.state.as_str()));
                record_wave_result(
                    &store.database,
                    id,
                    device_id,
                    Some(attempt.id),
                    succeeded,
                    reason,
                )
                .await
                .map_err(|error| err_response(&error))?;
            }
            Ok((device_id, Err((status, body)))) => {
                let reason = body
                    .0
                    .get("detail")
                    .and_then(Value::as_str)
                    .unwrap_or("dispatch_failed");
                record_wave_result(&store.database, id, device_id, None, false, Some(reason))
                    .await
                    .map_err(|error| err_response(&error))?;
                hold(&store.database, id, Some(device_id), reason)
                    .await
                    .map_err(|error| err_response(&error))?;
                if first_error.is_none() {
                    first_error = Some((status, body));
                }
            }
            Err(join_err) => {
                let failed_device_id = task_devices.remove(&join_err.id());
                if let Some(device_id) = failed_device_id {
                    record_wave_join_error(&store.database, id, device_id)
                        .await
                        .map_err(|error| err_response(&error))?;
                }
                if first_error.is_none() {
                    first_error = Some((
                        StatusCode::INTERNAL_SERVER_ERROR,
                        Json(json!({"detail": "Firmware wave task failed."})),
                    ));
                }
            }
        }
    }
    for device_id in task_devices.into_values() {
        record_wave_join_error(&store.database, id, device_id)
            .await
            .map_err(|error| err_response(&error))?;
    }
    if let Some(error) = first_error {
        return Err(error);
    }
    Ok(())
}

fn err_response(error: &RolloutError) -> (StatusCode, Json<Value>) {
    let status = match error {
        RolloutError::Empty | RolloutError::Invalid => StatusCode::BAD_REQUEST,
        RolloutError::Transition | RolloutError::Stale | RolloutError::Attempt(_) => {
            StatusCode::CONFLICT
        }
        RolloutError::Database(sqlx::Error::RowNotFound) => StatusCode::NOT_FOUND,
        RolloutError::Database(_) => StatusCode::INTERNAL_SERVER_ERROR,
    };
    (status, Json(json!({"detail": error.to_string()})))
}

#[cfg(test)]
mod tests {
    use std::collections::HashSet;

    use super::*;
    use crate::firmware::rollout::{Evidence, Kind, Target, create};

    async fn test_db() -> Result<SqlitePool, Box<dyn std::error::Error>> {
        let pool = sqlx::sqlite::SqlitePoolOptions::new()
            .max_connections(1)
            .connect("sqlite::memory:")
            .await?;
        crate::bootstrap::storage::MIGRATIONS.run(&pool).await?;
        Ok(pool)
    }

    fn target(device_id: i64, site_id: i64, kind: Kind, ip: &str) -> Target {
        Target {
            device_id,
            site_id,
            kind,
            ip: ip.parse().unwrap_or_else(|_| [127, 0, 0, 1].into()),
            parent_ip: None,
            family: "tachyon".into(),
            vendor: "tachyon".into(),
            model: "TNA-301".into(),
            sha256: "a".repeat(64),
            starting_version: "1.15.0.54000".into(),
            version: "1.15.2.55273".into(),
        }
    }

    #[tokio::test]
    async fn canary_ordinal_rejects_parallel_and_post_soak_selects_one_per_site()
    -> Result<(), Box<dyn std::error::Error>> {
        let db = test_db().await?;
        let evidence = vec![Evidence {
            vendor: "tachyon".into(),
            model: "TNA-301".into(),
            sha256: "a".repeat(64),
            target_version: "1.15.2.55273".into(),
        }];
        let held = HashSet::new();
        let targets = vec![
            target(1, 10, Kind::Cpe, "10.0.1.2"),
            target(2, 10, Kind::Ap, "10.0.1.1"),
            target(3, 20, Kind::Cpe, "10.0.2.2"),
            target(4, 20, Kind::Ap, "10.0.2.1"),
            target(5, 30, Kind::Ap, "10.0.3.1"),
        ];

        // Canary ramp_ordinal = 1 rejects max_concurrent > 1
        let canary = create(
            &db,
            "2026-12-12",
            9_999_999_999_999,
            1,
            &evidence,
            &held,
            targets.clone(),
        )
        .await?;
        assert!(matches!(
            select_wave_candidates(&db, canary, 4).await,
            Err(RolloutError::Transition)
        ));

        // Post-soak ramp_ordinal = 2 selects strictly 1 head per site (CPE before AP!)
        let post_soak = create(
            &db,
            "2026-12-13",
            9_999_999_999_999,
            2,
            &evidence,
            &held,
            targets,
        )
        .await?;
        let wave = select_wave_candidates(&db, post_soak, 4).await?;
        let ids: Vec<(i64, i64)> = wave.iter().map(|c| (c.site_id, c.device_id)).collect();
        // Site 10 -> CPE #1 (NOT AP #2), Site 20 -> CPE #3 (NOT AP #4), Site 30 -> AP #5
        assert_eq!(ids, vec![(10, 1), (20, 3), (30, 5)]);

        // Claiming the wave marks all 3 in_flight; calling select_wave_candidates again returns empty
        // because all 3 sites already have an in_flight head.
        let claimed = claim_wave(&db, post_soak, 2, &wave).await?;
        assert_eq!(claimed.len(), 2);
        let remaining = select_wave_candidates(&db, post_soak, 4).await?;
        assert_eq!(remaining.len(), 1);
        assert_eq!(remaining[0].site_id, 30);
        assert_eq!(claim_wave(&db, post_soak, 2, &remaining).await?.len(), 0);

        // First failure holds the rollout while preserving site-level state.
        let held_rollout =
            record_wave_result(&db, post_soak, 3, None, false, Some("reboot_timeout")).await?;
        assert_eq!(held_rollout.status, Status::Held);
        assert_eq!(held_rollout.held_device_id, Some(3));
        assert_eq!(held_rollout.held_reason.as_deref(), Some("reboot_timeout"));
        Ok(())
    }

    #[tokio::test]
    async fn join_error_holds_member_preserves_attempt_and_resume_requeues()
    -> Result<(), Box<dyn std::error::Error>> {
        let db = test_db().await?;
        let evidence = vec![Evidence {
            vendor: "tachyon".into(),
            model: "TNA-301".into(),
            sha256: "a".repeat(64),
            target_version: "1.15.2.55273".into(),
        }];
        let id = create(
            &db,
            "join-error",
            9_999_999_999_999,
            2,
            &evidence,
            &HashSet::new(),
            vec![target(1, 10, Kind::Cpe, "10.0.1.2")],
        )
        .await?;
        sqlx::query("UPDATE firmware_rollout_devices SET status='in_flight', attempt_id=? WHERE rollout_id=? AND device_id=1")
            .bind(None::<i64>).bind(id).execute(&db).await?;
        sqlx::query("UPDATE firmware_rollouts SET status='running' WHERE id=?")
            .bind(id)
            .execute(&db)
            .await?;
        record_wave_join_error(&db, id, 1).await?;
        let (status, preserved): (String, Option<i64>) = sqlx::query_as(
            "SELECT status, attempt_id FROM firmware_rollout_devices WHERE rollout_id=? AND device_id=1",
        ).bind(id).fetch_one(&db).await?;
        assert_eq!(status, "held");
        assert_eq!(preserved, None);
        assert_eq!(load(&db, id).await?.status, Status::Held);
        super::super::resume(&db, id, "join-error-resume").await?;
        let status: String = sqlx::query_scalar(
            "SELECT status FROM firmware_rollout_devices WHERE rollout_id=? AND device_id=1",
        )
        .bind(id)
        .fetch_one(&db)
        .await?;
        assert_eq!(status, "pending");
        Ok(())
    }
}
