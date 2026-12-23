use std::collections::HashSet;

use sha2::{Digest, Sha256};
use sqlx::SqlitePool;

use super::{Evidence, RolloutError, Target, bench_proven, family_proven, serial_order};

/// Create a queued rollout. Held families and devices without bench
/// evidence are excluded (fail closed); membership is frozen in serial order.
#[cfg(test)]
pub(crate) async fn create(
    db: &SqlitePool,
    window_key: &str,
    cutoff_utc_ms: i64,
    ramp_ordinal: i64,
    evidence: &[Evidence],
    held_families: &HashSet<String>,
    targets: Vec<Target>,
) -> Result<i64, RolloutError> {
    create_scheduled(
        db,
        window_key,
        cutoff_utc_ms,
        ramp_ordinal,
        false,
        None,
        evidence,
        held_families,
        targets,
    )
    .await
}

/// Create a rollout with an explicit schedule binding. `start_utc_ms` must
/// precede `cutoff_utc_ms` for scheduled rollouts.
#[cfg(test)]
#[expect(
    clippy::too_many_arguments,
    reason = "Keep the frozen rollout insert and digest in one transaction"
)]
pub(crate) async fn create_scheduled(
    db: &SqlitePool,
    window_key: &str,
    cutoff_utc_ms: i64,
    ramp_ordinal: i64,
    scheduled: bool,
    start_utc_ms: Option<i64>,
    evidence: &[Evidence],
    held_families: &HashSet<String>,
    targets: Vec<Target>,
) -> Result<i64, RolloutError> {
    let mut tx = db.begin_with("BEGIN IMMEDIATE").await?;
    let id = insert(
        &mut tx,
        window_key,
        cutoff_utc_ms,
        ramp_ordinal,
        scheduled,
        start_utc_ms,
        evidence,
        held_families,
        targets,
        false,
    )
    .await?;
    tx.commit().await?;
    Ok(id)
}

#[expect(
    clippy::too_many_arguments,
    reason = "The caller can commit approvals and the scheduled plan together"
)]
pub(super) async fn insert(
    tx: &mut sqlx::SqliteConnection,
    window_key: &str,
    cutoff_utc_ms: i64,
    ramp_ordinal: i64,
    scheduled: bool,
    start_utc_ms: Option<i64>,
    evidence: &[Evidence],
    held_families: &HashSet<String>,
    mut targets: Vec<Target>,
    bench: bool,
) -> Result<i64, RolloutError> {
    if window_key.trim().is_empty() || ramp_ordinal <= 0 {
        return Err(RolloutError::Invalid);
    }
    if scheduled && start_utc_ms.is_none_or(|start| start >= cutoff_utc_ms) {
        return Err(RolloutError::Invalid);
    }
    if !scheduled && start_utc_ms.is_some() {
        return Err(RolloutError::Invalid);
    }
    targets.retain(|target| {
        family_proven(target, bench)
            && bench_proven(evidence, target)
            && !held_families.contains(&target.family)
    });
    serial_order(&mut targets);
    targets.dedup_by(|a, b| a.device_id == b.device_id);
    if targets.is_empty() {
        return Err(RolloutError::Empty);
    }

    let mut seen = HashSet::with_capacity(targets.len());
    if targets.iter().any(|target| !seen.insert(target.device_id)) {
        return Err(RolloutError::Invalid);
    }
    sqlx::query(
        "INSERT INTO firmware_rollouts (status, window_key, cutoff_utc_ms, ramp_ordinal, job_id, scheduled, start_utc_ms) \
         VALUES ('queued', ?, ?, ?, '', ?, ?)",
    )
    .bind(window_key)
    .bind(cutoff_utc_ms)
    .bind(ramp_ordinal)
    .bind(i64::from(scheduled))
    .bind(start_utc_ms)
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
    let plan_digest = digest(
        id,
        window_key,
        start_utc_ms,
        cutoff_utc_ms,
        scheduled,
        &targets,
    );
    sqlx::query("UPDATE firmware_rollouts SET plan_digest=? WHERE id=?")
        .bind(plan_digest)
        .bind(id)
        .execute(&mut *tx)
        .await?;

    Ok(id)
}

pub(super) fn digest(
    id: i64,
    window_key: &str,
    start_utc_ms: Option<i64>,
    cutoff_utc_ms: i64,
    scheduled: bool,
    targets: &[Target],
) -> String {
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
    let start_part = start_utc_ms.map_or_else(|| "-".to_string(), |start| start.to_string());
    let canonical = format!(
        "firmware_rollout:v2:{id}:{window_key}:{}:{start_part}:{cutoff_utc_ms}:{specification}",
        i64::from(scheduled)
    );
    let mut plan_digest = String::with_capacity(64);
    for byte in Sha256::digest(canonical.as_bytes()) {
        use std::fmt::Write as _;
        let _ = write!(plan_digest, "{byte:02x}");
    }
    plan_digest
}

pub(crate) async fn members(
    db: &SqlitePool,
    id: i64,
    evidence: bool,
) -> Result<Vec<MemberView>, RolloutError> {
    let rows = sqlx::query_as::<_, MemberView>(
        "SELECT d.position, d.device_id, d.kind, d.status,
                CASE WHEN ?1 THEN d.attempt_id END AS attempt_id,
                CASE WHEN ?1 THEN a.grant_id END AS grant_id,
                CASE WHEN ?1 THEN d.vendor END AS vendor,
                CASE WHEN ?1 THEN d.family END AS family,
                CASE WHEN ?1 THEN d.model END AS model,
                CASE WHEN ?1 THEN d.target_version END AS target_version,
                CASE WHEN ?1 THEN d.starting_version END AS starting_version,
                i.ip, i.hostname, a.created_at AS attempt_started_at,
                CASE WHEN a.state IN ('succeeded','failed','held') THEN a.updated_at END AS attempt_ended_at,
                a.outcome
         FROM firmware_rollout_devices d
         LEFT JOIN firmware_attempts a ON ?1 AND a.id=d.attempt_id AND a.device_id=d.device_id
         LEFT JOIN devices i ON ?1 AND i.id=d.device_id
         WHERE d.rollout_id=?2 ORDER BY d.position",
    )
    .bind(evidence)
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
    #[serde(skip_serializing_if = "Option::is_none")]
    pub attempt_id: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub grant_id: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub vendor: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub family: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub target_version: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub starting_version: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub ip: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub hostname: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub attempt_started_at: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub attempt_ended_at: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub outcome: Option<String>,
}

pub(super) async fn release_weather_claim(
    db: &SqlitePool,
    rollout_id: i64,
    device_id: i64,
    first_step: bool,
) -> Result<(), RolloutError> {
    let mut tx = db.begin_with("BEGIN IMMEDIATE").await?;
    let released = sqlx::query(
        "UPDATE firmware_rollout_devices SET status='pending', result_reason='weather_hold'
         WHERE rollout_id=? AND device_id=? AND status='in_flight'",
    )
    .bind(rollout_id)
    .bind(device_id)
    .execute(&mut *tx)
    .await?;
    if released.rows_affected() != 1 {
        return Err(RolloutError::Stale);
    }
    if first_step {
        // The weather check runs before the first grant is bound.
        sqlx::query("UPDATE firmware_rollouts SET status='queued' WHERE id=? AND status='running'")
            .bind(rollout_id)
            .execute(&mut *tx)
            .await?;
    }
    tx.commit().await?;
    Ok(())
}
