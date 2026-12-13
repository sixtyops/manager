//! Live-topology wave selection, claiming, and result recording.
//!
//! A CPE may roam to a different AP or site after the rollout froze its
//! membership, so every decision here reads the live `devices` row
//! (`COALESCE(d.site_id, frd.site_id)`, live role, and live parent) instead
//! of the frozen `firmware_rollout_devices.site_id`.

use std::collections::{HashMap, HashSet};

use sqlx::{Row, SqlitePool};

use super::super::{
    Rollout, RolloutError, Status, attempt_needs_proof, load, rollout_from, success_is_verified,
};
use super::{MAX_WAVE_CONCURRENCY, WaveCandidate};
use crate::firmware::attempt::Attempt;

/// The unfinished live parent AP of a CPE, if the CPE must defer to it.
/// `unfinished_aps` must contain only unfinished rollout members whose
/// live role is `ap`; a non-AP parent never triggers deferral.
fn deferred_parent(
    live_role: Option<&str>,
    live_parent: Option<i64>,
    unfinished_aps: &HashSet<i64>,
) -> Option<i64> {
    if !live_role.is_some_and(|role| role.eq_ignore_ascii_case("cpe")) {
        return None;
    }
    live_parent.filter(|parent| unfinished_aps.contains(parent))
}

/// Unfinished rollout members whose live role is `ap`, and live sites blocked
/// by an in-flight, failed, or held member.
async fn rollout_site_sets(
    db: &SqlitePool,
    rollout_id: i64,
) -> Result<(HashSet<i64>, HashSet<i64>), RolloutError> {
    let unfinished_aps: HashSet<i64> = sqlx::query_scalar(
        "SELECT frd.device_id FROM firmware_rollout_devices frd \
         JOIN devices d ON d.id = frd.device_id \
         WHERE frd.rollout_id=? AND frd.status!='succeeded' AND LOWER(d.role)='ap'",
    )
    .bind(rollout_id)
    .fetch_all(db)
    .await?
    .into_iter()
    .collect();
    let blocked_sites: HashSet<i64> = sqlx::query_scalar(
        "SELECT COALESCE(d.site_id, frd.site_id) FROM firmware_rollout_devices frd \
         LEFT JOIN devices d ON d.id = frd.device_id \
         WHERE frd.rollout_id=? AND frd.status IN ('in_flight', 'failed', 'held')",
    )
    .bind(rollout_id)
    .fetch_all(db)
    .await?
    .into_iter()
    .collect();
    Ok((unfinished_aps, blocked_sites))
}

/// Select up to `max_concurrent` site-head candidates (strictly <= 1 per `site_id`,
/// each the lowest unfinished `position` in its site).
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
    let rows = sqlx::query(
        "SELECT frd.device_id AS device_id, frd.status AS status, frd.attempt_id AS attempt_id, \
         frd.artifact_sha256 AS artifact_sha256, frd.starting_version AS starting_version, \
         frd.target_version AS target_version, COALESCE(d.site_id, frd.site_id) AS site_id, \
         d.role AS live_role, d.parent_device_id AS live_parent \
         FROM firmware_rollout_devices frd LEFT JOIN devices d ON d.id = frd.device_id \
         WHERE frd.rollout_id=? AND frd.status!='succeeded' ORDER BY frd.position ASC",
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

    let (unfinished_aps, blocked_sites) = rollout_site_sets(db, rollout_id).await?;
    let mut seen_sites = HashSet::new();
    let mut deferred_parents: HashMap<i64, HashSet<i64>> = HashMap::new();
    let mut selected = Vec::new();
    for row in rows {
        let site_id: i64 = row.try_get("site_id")?;
        let status: String = row.try_get("status")?;
        // Only the lowest unfinished position in each live site is eligible; a
        // non-pending head blocks the rest of that live site in this wave.
        if status != "pending" {
            seen_sites.insert(site_id);
            continue;
        }
        if blocked_sites.contains(&site_id) || seen_sites.contains(&site_id) {
            continue;
        }
        let device_id: i64 = row.try_get("device_id")?;
        // A deferred CPE at this site lets only its own live parent AP run ahead.
        if let Some(parents) = deferred_parents.get(&site_id) {
            if !parents.contains(&device_id) {
                continue;
            }
        } else {
            let live_role: Option<String> = row.try_get("live_role")?;
            let live_parent: Option<i64> = row.try_get("live_parent")?;
            if let Some(parent) =
                deferred_parent(live_role.as_deref(), live_parent, &unfinished_aps)
            {
                deferred_parents.entry(site_id).or_default().insert(parent);
                continue;
            }
        }
        seen_sites.insert(site_id);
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

/// Whether `candidate_id` is the site head, or the live parent AP of a
/// deferred head CPE at `live_site`. Only that parent may run ahead.
async fn site_head_eligible(
    conn: &mut sqlx::SqliteConnection,
    rollout_id: i64,
    live_site: i64,
    candidate_id: i64,
) -> Result<bool, RolloutError> {
    let head: Option<(i64, Option<String>, Option<i64>)> = sqlx::query_as(
        "SELECT frd.device_id, d.role, d.parent_device_id \
         FROM firmware_rollout_devices frd LEFT JOIN devices d ON d.id = frd.device_id \
         WHERE frd.rollout_id=? AND COALESCE(d.site_id, frd.site_id)=? AND frd.status!='succeeded' \
         ORDER BY frd.position ASC LIMIT 1",
    )
    .bind(rollout_id)
    .bind(live_site)
    .fetch_optional(&mut *conn)
    .await?;
    let Some((head_id, role, parent)) = head else {
        return Ok(false);
    };
    if !role
        .as_deref()
        .is_some_and(|role| role.eq_ignore_ascii_case("cpe"))
    {
        return Ok(candidate_id == head_id);
    }
    let Some(parent) = parent else {
        return Ok(candidate_id == head_id);
    };
    let parent_unfinished_ap: bool = sqlx::query_scalar(
        "SELECT EXISTS(SELECT 1 FROM firmware_rollout_devices frd \
         JOIN devices pd ON pd.id = frd.device_id \
         WHERE frd.rollout_id=? AND frd.device_id=? AND frd.status!='succeeded' \
         AND LOWER(pd.role)='ap')",
    )
    .bind(rollout_id)
    .bind(parent)
    .fetch_one(&mut *conn)
    .await?;
    Ok(if parent_unfinished_ap {
        candidate_id == parent
    } else {
        candidate_id == head_id
    })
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
    let mut claimed_live_sites = HashSet::with_capacity(candidates.len());
    for candidate in candidates {
        if claimed.len() >= slots {
            break;
        }
        // Re-read the live site inside the transaction: a CPE may have roamed
        // to another site between selection and claiming.
        let live_site: i64 = sqlx::query_scalar(
            "SELECT COALESCE(d.site_id, frd.site_id) FROM firmware_rollout_devices frd \
             LEFT JOIN devices d ON d.id = frd.device_id WHERE frd.rollout_id=? AND frd.device_id=?",
        )
        .bind(rollout_id)
        .bind(candidate.device_id)
        .fetch_one(&mut *tx)
        .await?;
        if claimed_live_sites.contains(&live_site) {
            continue;
        }
        if !site_head_eligible(&mut tx, rollout_id, live_site, candidate.device_id).await? {
            continue;
        }
        let site_active: bool = sqlx::query_scalar(
            "SELECT EXISTS(SELECT 1 FROM firmware_rollout_devices frd \
             LEFT JOIN devices d ON d.id = frd.device_id \
             WHERE frd.rollout_id=? AND COALESCE(d.site_id, frd.site_id)=? AND frd.status='in_flight')",
        )
        .bind(rollout_id)
        .bind(live_site)
        .fetch_one(&mut *tx)
        .await?;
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
            claimed_live_sites.insert(live_site);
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
    if !matches!(rollout.status, Status::Running | Status::Held) {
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
