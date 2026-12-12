use std::collections::HashSet;

use sha2::{Digest, Sha256};
use sqlx::SqlitePool;

use super::{Evidence, RolloutError, Target, bench_proven, family_proven, serial_order};

/// Create a queued rollout. Held families and devices without bench
/// evidence are excluded (fail closed); membership is frozen in serial order.
pub(crate) async fn create(
    db: &SqlitePool,
    window_key: &str,
    cutoff_utc_ms: i64,
    ramp_ordinal: i64,
    evidence: &[Evidence],
    held_families: &HashSet<String>,
    mut targets: Vec<Target>,
) -> Result<i64, RolloutError> {
    if window_key.trim().is_empty() || ramp_ordinal <= 0 {
        return Err(RolloutError::Invalid);
    }
    targets.retain(|target| {
        family_proven(target)
            && bench_proven(evidence, target)
            && !held_families.contains(&target.family)
    });
    serial_order(&mut targets);
    targets.dedup_by(|a, b| a.device_id == b.device_id);
    if targets.is_empty() {
        return Err(RolloutError::Empty);
    }
    let mut tx = db.begin_with("BEGIN IMMEDIATE").await?;
    let mut seen = HashSet::with_capacity(targets.len());
    if targets.iter().any(|target| !seen.insert(target.device_id)) {
        return Err(RolloutError::Invalid);
    }
    sqlx::query(
        "INSERT INTO firmware_rollouts (status, window_key, cutoff_utc_ms, ramp_ordinal, job_id) \
         VALUES ('queued', ?, ?, ?, '')",
    )
    .bind(window_key)
    .bind(cutoff_utc_ms)
    .bind(ramp_ordinal)
    .execute(&mut *tx)
    .await?;
    let id = sqlx::query_scalar("SELECT last_insert_rowid()")
        .fetch_one(&mut *tx)
        .await?;
    sqlx::query("UPDATE firmware_rollouts SET job_id=? WHERE id=?")
        .bind(format!("fw-{id}"))
        .bind(id)
        .execute(&mut *tx)
        .await?;
    for (position, target) in targets.iter().enumerate() {
        sqlx::query(
            "INSERT INTO firmware_rollout_devices (rollout_id, position, device_id, site_id, kind, \
             family, vendor, model, artifact_sha256, starting_version, target_version) \
             VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)",
        )
        .bind(id)
        .bind(i64::try_from(position).unwrap_or(i64::MAX))
        .bind(target.device_id)
        .bind(target.site_id)
        .bind(target.kind.as_str())
        .bind(&target.family)
        .bind(&target.vendor)
        .bind(&target.model)
        .bind(&target.sha256)
        .bind(&target.starting_version)
        .bind(&target.version)
        .execute(&mut *tx)
        .await?;
    }
    let specification = targets
        .iter()
        .map(|target| {
            format!(
                "{}:{}:{}:{}:{}:{}:{}",
                target.device_id,
                target.kind.as_str(),
                target.ip,
                target.model,
                target.sha256,
                target.starting_version,
                target.version
            )
        })
        .collect::<Vec<_>>()
        .join(",");
    let canonical = format!("firmware_rollout:v1:{id}:{window_key}:{specification}");
    let mut plan_digest = String::with_capacity(64);
    for byte in Sha256::digest(canonical.as_bytes()) {
        use std::fmt::Write as _;
        let _ = write!(plan_digest, "{byte:02x}");
    }
    sqlx::query("UPDATE firmware_rollouts SET plan_digest=? WHERE id=?")
        .bind(plan_digest)
        .bind(id)
        .execute(&mut *tx)
        .await?;
    tx.commit().await?;
    Ok(id)
}

pub(crate) async fn members(db: &SqlitePool, id: i64) -> Result<Vec<MemberView>, RolloutError> {
    let rows = sqlx::query_as::<_, MemberView>(
        "SELECT position, device_id, kind, status FROM firmware_rollout_devices \
         WHERE rollout_id=? ORDER BY position",
    )
    .bind(id)
    .fetch_all(db)
    .await?;
    Ok(rows)
}

#[derive(Debug, Clone, sqlx::FromRow, serde::Serialize)]
pub(crate) struct MemberView {
    pub position: i64,
    pub device_id: i64,
    pub kind: String,
    pub status: String,
}
