//! Serial firmware rollouts (B7d): durable, one device at a time.
//!
//! States: `queued -> running -> held | complete`, plus `cancelled`.
//! Write boundary: membership order is frozen at creation; only the head
//! (lowest unfinished position) may be dispatched or record a result.
//! Failure rules: the first failure, Stop, an explicit cancel, cutoff, or
//! a failed live eligibility recheck holds the rollout at that device and
//! no later device is dispatched. Resume resets only the held device to
//! pending (same position, first again), is idempotent per operation key,
//! and a non-terminal B7a attempt on it blocks new dispatch until that
//! attempt is proved (`blocked_pending_attempt`); a terminally failed
//! attempt may be redispatched to the same device. Live eligibility is
//! rechecked by the caller at every step via B7a `check_eligibility`.
//! Protocol proof comes from `family_proven`; release approval comes from
//! the runtime firmware approval rows supplied as exact evidence. Hardware
//! `YubiKey` arming authorizes the frozen rollout plan and maintenance window.

use std::net::IpAddr;

use sqlx::{Row, SqlitePool};
use thiserror::Error;

use super::attempt::{Attempt, AttemptError, State as AttemptState};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Kind {
    Cpe,
    Ap,
    Switch,
}
impl Kind {
    fn rank(self) -> u8 {
        match self {
            Self::Cpe => 0,
            Self::Ap => 1,
            Self::Switch => 2,
        }
    }
    fn as_str(self) -> &'static str {
        match self {
            Self::Cpe => "cpe",
            Self::Ap => "ap",
            Self::Switch => "switch",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct Target {
    pub device_id: i64,
    pub site_id: i64,
    pub kind: Kind,
    pub ip: IpAddr,
    pub parent_ip: Option<IpAddr>,
    pub family: String,
    pub vendor: String,
    pub model: String,
    pub sha256: String,
    pub starting_version: String,
    pub version: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct Evidence {
    pub vendor: String,
    pub model: String,
    pub sha256: String,
    pub target_version: String,
}

fn bench_proven(evidence: &[Evidence], target: &Target) -> bool {
    evidence.iter().any(|row| {
        row.vendor == target.vendor
            && row.model == target.model
            && row.sha256 == target.sha256
            && row.target_version == target.version
    })
}

/// SAFETY INVARIANT: use the dispatch proof for every vendor. Membership must
/// match dispatch, or an unproven model stops the queue at dispatch.
fn family_proven(target: &Target, bench: bool) -> bool {
    super::dispatch::protocol_allowed(
        &target.vendor,
        super::protocol::Versions {
            model: &target.model,
            starting: &target.starting_version,
            target: &target.version,
            digest: &target.sha256,
        },
        bench,
    )
}

/// Per-site serial order: site, then CPE/AP/switch, then IP, then parent AP.
pub(super) fn serial_order(targets: &mut [Target]) {
    targets.sort_by(|a, b| {
        (a.site_id, a.kind.rank(), a.ip, a.parent_ip, a.device_id).cmp(&(
            b.site_id,
            b.kind.rank(),
            b.ip,
            b.parent_ip,
            b.device_id,
        ))
    });
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Status {
    Queued,
    Running,
    Held,
    Complete,
    Cancelled,
}
impl Status {
    fn as_str(self) -> &'static str {
        match self {
            Self::Queued => "queued",
            Self::Running => "running",
            Self::Held => "held",
            Self::Complete => "complete",
            Self::Cancelled => "cancelled",
        }
    }
    fn parse(value: &str) -> Option<Self> {
        Some(match value {
            "queued" => Self::Queued,
            "running" => Self::Running,
            "held" => Self::Held,
            "complete" => Self::Complete,
            "cancelled" => Self::Cancelled,
            _ => return None,
        })
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct Rollout {
    pub id: i64,
    pub job_id: String,
    pub status: Status,
    pub window_key: String,
    pub cutoff_utc_ms: i64,
    pub start_utc_ms: Option<i64>,
    pub scheduled: bool,
    pub ramp_ordinal: i64,
    pub held_device_id: Option<i64>,
    pub held_reason: Option<String>,
    pub resume_key: Option<String>,
    pub plan_digest: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct Member {
    pub device_id: i64,
    pub attempt_id: Option<i64>,
}

#[derive(Debug, Error)]
pub(super) enum RolloutError {
    #[error("no eligible devices with bench evidence")]
    Empty,
    #[error("invalid rollout operation")]
    Invalid,
    #[error("rollout transition is not allowed")]
    Transition,
    #[error("device is not the rollout head")]
    Stale,
    #[error("Scheduled maintenance window has not opened yet.")]
    NotYetOpen,
    #[error(transparent)]
    Attempt(#[from] AttemptError),
    #[error(transparent)]
    Database(#[from] sqlx::Error),
}

/// Next action for the scheduler. `eligible` is the caller's live B7a
/// recheck for the head device at this instant.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum Decision {
    Dispatch {
        device_id: i64,
    },
    Snoozed,
    BlockedPendingAttempt {
        device_id: i64,
    },
    Held {
        device_id: Option<i64>,
        reason: String,
    },
    Complete,
    Cancelled,
}

/// A linked attempt blocks new dispatch unless it terminally failed
/// (retry the same device) — success must be recorded on the rollout first.
fn attempt_needs_proof(state: AttemptState) -> bool {
    !matches!(state, AttemptState::Failed)
}

fn rollout_from(row: &sqlx::sqlite::SqliteRow) -> Result<Rollout, RolloutError> {
    let status: String = row.try_get("status")?;
    Ok(Rollout {
        id: row.try_get("id")?,
        job_id: row.try_get("job_id")?,
        status: Status::parse(&status).ok_or(RolloutError::Transition)?,
        window_key: row.try_get("window_key")?,
        cutoff_utc_ms: row.try_get("cutoff_utc_ms")?,
        start_utc_ms: row.try_get("start_utc_ms")?,
        scheduled: row.try_get::<i64, _>("scheduled")? != 0,
        ramp_ordinal: row.try_get("ramp_ordinal")?,
        held_device_id: row.try_get("held_device_id")?,
        held_reason: row.try_get("held_reason")?,
        resume_key: row.try_get("resume_key")?,
        plan_digest: row.try_get("plan_digest")?,
    })
}

pub(super) async fn load(db: &SqlitePool, id: i64) -> Result<Rollout, RolloutError> {
    let row = sqlx::query("SELECT * FROM firmware_rollouts WHERE id=?")
        .bind(id)
        .fetch_one(db)
        .await?;
    rollout_from(&row)
}

async fn head(db: &SqlitePool, rollout_id: i64) -> Result<Option<Member>, RolloutError> {
    let row = sqlx::query(
        "SELECT device_id, attempt_id FROM firmware_rollout_devices \
         WHERE rollout_id=? AND status!='succeeded' ORDER BY position LIMIT 1",
    )
    .bind(rollout_id)
    .fetch_optional(db)
    .await?;
    Ok(row.map(|row| Member {
        device_id: row.get("device_id"),
        attempt_id: row.get("attempt_id"),
    }))
}

async fn hold(
    db: &SqlitePool,
    rollout_id: i64,
    device_id: Option<i64>,
    reason: &str,
) -> Result<(), RolloutError> {
    sqlx::query(
        "UPDATE firmware_rollouts SET status='held', held_device_id=?, held_reason=?, \
         updated_at=strftime('%Y-%m-%dT%H:%M:%fZ','now') \
         WHERE id=? AND status IN ('queued','running')",
    )
    .bind(device_id)
    .bind(reason)
    .bind(rollout_id)
    .execute(db)
    .await?;
    Ok(())
}

fn snooze_label(until: i64, reason: Option<&str>) -> String {
    let mut label = jiff::Timestamp::from_second(until).map_or_else(
        |_| "Snoozed".to_owned(),
        |time| time.strftime("Snoozed until %b %-d").to_string(),
    );
    if let Some(reason) = reason {
        label.push_str(" — ");
        label.push_str(reason);
    }
    label
}

pub(super) mod overview;
mod persistence;
pub(super) mod present;
mod schedule;
#[cfg(test)]
pub(crate) use persistence::create_scheduled;
pub(crate) use persistence::members;
pub(crate) use schedule::next_window;

/// True when a scheduled rollout must stay queued until `start_utc_ms`.
pub(super) fn not_yet_open(rollout: &Rollout, now_utc_ms: i64) -> bool {
    // Fail closed: a scheduled rollout with no start time never opens.
    (rollout.scheduled && rollout.start_utc_ms.is_none())
        || rollout.start_utc_ms.is_some_and(|start| now_utc_ms < start)
}

/// Decide the next dispatch. Stop, cutoff, or failed live eligibility
/// freezes the rollout at the head; nothing later is dispatched.
pub(super) async fn next_dispatch(
    db: &SqlitePool,
    rollout_id: i64,
    now_utc_ms: i64,
    stopped: bool,
    eligible: bool,
) -> Result<Decision, RolloutError> {
    let rollout = load(db, rollout_id).await?;
    match rollout.status {
        Status::Complete => return Ok(Decision::Complete),
        Status::Cancelled => return Ok(Decision::Cancelled),
        Status::Held => {
            return Ok(Decision::Held {
                device_id: rollout.held_device_id,
                reason: rollout.held_reason.unwrap_or_else(|| "held".into()),
            });
        }
        Status::Queued | Status::Running => {}
    }
    if not_yet_open(&rollout, now_utc_ms) {
        return Err(RolloutError::NotYetOpen);
    }
    let Some(head) = head(db, rollout_id).await? else {
        sqlx::query("UPDATE firmware_rollouts SET status='complete' WHERE id=? AND status IN ('queued','running')")
            .bind(rollout_id).execute(db).await?;
        return Ok(Decision::Complete);
    };
    let freeze = if stopped {
        Some("stop")
    } else if now_utc_ms >= rollout.cutoff_utc_ms {
        Some("cutoff")
    } else if !eligible {
        Some("ineligible")
    } else {
        None
    };
    if let Some(reason) = freeze {
        hold(db, rollout_id, Some(head.device_id), reason).await?;
        return Ok(Decision::Held {
            device_id: Some(head.device_id),
            reason: reason.into(),
        });
    }
    if let Some(attempt_id) = head.attempt_id {
        let attempt = Attempt::load(db, attempt_id).await?;
        if attempt.device_id != head.device_id {
            return Err(RolloutError::Stale);
        }
        if attempt_needs_proof(attempt.state) {
            return Ok(Decision::BlockedPendingAttempt {
                device_id: head.device_id,
            });
        }
    }
    let mut tx = db.begin_with("BEGIN IMMEDIATE").await?;
    if sqlx::query_scalar::<_, bool>(
        "SELECT EXISTS(SELECT 1 FROM active_firmware_snoozes WHERE device_id=?)",
    )
    .bind(head.device_id)
    .fetch_one(&mut *tx)
    .await?
    {
        tx.rollback().await?;
        return Ok(Decision::Snoozed);
    }
    let updated = sqlx::query(
        "UPDATE firmware_rollout_devices SET status='in_flight' WHERE rollout_id=? AND device_id=? AND status='pending'",
    )
    .bind(rollout_id)
    .bind(head.device_id)
    .execute(&mut *tx)
    .await?;
    if updated.rows_affected() != 1 {
        tx.rollback().await?;
        return Err(RolloutError::Stale);
    }
    sqlx::query("UPDATE firmware_rollouts SET status='running', held_device_id=NULL, held_reason=NULL WHERE id=?")
        .bind(rollout_id)
        .execute(&mut *tx)
        .await?;
    tx.commit().await?;
    Ok(Decision::Dispatch {
        device_id: head.device_id,
    })
}

/// Record the head device's B7a attempt outcome. First failure holds.
async fn success_is_verified(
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
    if !matches!(rollout.status, Status::Running | Status::Held) {
        return Err(RolloutError::Transition);
    }
    let head_pos: Option<i64> = sqlx::query_scalar(
        "SELECT MIN(position) FROM firmware_rollout_devices WHERE rollout_id=? AND status!='succeeded'",
    )
    .bind(rollout_id)
    .fetch_one(&mut *tx)
    .await?;
    let is_head = sqlx::query_scalar::<_, i64>(
        "SELECT position FROM firmware_rollout_devices WHERE rollout_id=? AND device_id=?",
    )
    .bind(rollout_id)
    .bind(device_id)
    .fetch_one(&mut *tx)
    .await?;
    if Some(is_head) != head_pos {
        return Err(RolloutError::Stale);
    }
    if succeeded {
        if !success_is_verified(&mut tx, rollout_id, device_id, attempt_id).await? {
            sqlx::query(
                "UPDATE firmware_rollouts SET status='held', held_device_id=?, held_reason='unverified_attempt', \
                 updated_at=strftime('%Y-%m-%dT%H:%M:%fZ','now') WHERE id=?",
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
             updated_at=strftime('%Y-%m-%dT%H:%M:%fZ','now') WHERE id=?",
        )
        .bind(status)
        .bind(rollout_id)
        .execute(&mut *tx)
        .await?;
    } else {
        sqlx::query(
            "UPDATE firmware_rollout_devices SET status='failed', attempt_id=? WHERE rollout_id=? AND device_id=?",
        )
        .bind(attempt_id)
        .bind(rollout_id)
        .bind(device_id)
        .execute(&mut *tx)
        .await?;
        sqlx::query(
            "UPDATE firmware_rollouts SET status='held', held_device_id=?, held_reason=?, \
             updated_at=strftime('%Y-%m-%dT%H:%M:%fZ','now') WHERE id=?",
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

/// Resume a held rollout at the failed device. Repeating with the same
/// operation key after read-back is a no-op.
pub(super) async fn resume(
    db: &SqlitePool,
    rollout_id: i64,
    operation_key: &str,
) -> Result<Rollout, RolloutError> {
    if operation_key.trim().is_empty() {
        return Err(RolloutError::Invalid);
    }
    let current = load(db, rollout_id).await?;
    if current.resume_key.as_deref() == Some(operation_key) && current.status == Status::Running {
        return Ok(current);
    }
    if current.status != Status::Held {
        return Err(RolloutError::Transition);
    }
    if current.held_reason.as_deref() == Some("cutoff") {
        return Err(RolloutError::Transition);
    }
    let mut tx = db.begin_with("BEGIN IMMEDIATE").await?;
    let awaiting_readback: bool = sqlx::query_scalar(concat!(
        "SELECT EXISTS(SELECT 1 FROM firmware_rollout_devices d
             WHERE d.rollout_id=? AND (",
        super::leases::pending_firmware_recovery!("d.device_id"),
        "
               OR EXISTS (SELECT 1 FROM queue_site_leases l
                 WHERE l.owner='firmware-attempt-' || d.attempt_id
                    OR l.owner GLOB ('firmware-attempt-' || d.attempt_id || '-*'))))"
    ))
    .bind(rollout_id)
    .fetch_one(&mut *tx)
    .await?;
    if awaiting_readback {
        return Err(RolloutError::Transition);
    }
    sqlx::query(
        "UPDATE firmware_rollout_devices SET status='pending' WHERE rollout_id=? AND status IN ('failed','held')",
    )
    .bind(rollout_id)
    .execute(&mut *tx)
    .await?;
    if let Some(device_id) = current.held_device_id {
        sqlx::query(
            "UPDATE firmware_rollout_devices SET status='pending' WHERE rollout_id=? AND device_id=? AND status!='succeeded'",
        )
        .bind(rollout_id)
        .bind(device_id)
        .execute(&mut *tx)
        .await?;
    }
    let updated = sqlx::query(
        "UPDATE firmware_rollouts SET status='running', held_device_id=NULL, held_reason=NULL, resume_key=?, \
         updated_at=strftime('%Y-%m-%dT%H:%M:%fZ','now') WHERE id=? AND status='held'",
    )
    .bind(operation_key)
    .bind(rollout_id)
    .execute(&mut *tx)
    .await?;
    if updated.rows_affected() != 1 {
        return Err(RolloutError::Stale);
    }
    tx.commit().await?;
    load(db, rollout_id).await
}

pub(super) async fn cancel(db: &SqlitePool, rollout_id: i64) -> Result<Rollout, RolloutError> {
    let mut tx = db.begin_with("BEGIN IMMEDIATE").await?;
    let updated = sqlx::query(
        "UPDATE firmware_rollouts SET status='cancelled', updated_at=strftime('%Y-%m-%dT%H:%M:%fZ','now')
         WHERE id=? AND status IN ('queued','running','held','cancelled')",
    )
    .bind(rollout_id)
    .execute(&mut *tx)
    .await?;
    if updated.rows_affected() != 1 {
        return Err(RolloutError::Transition);
    }
    super::leases::clear_cancelled_holds(&mut tx).await?;
    tx.commit().await?;
    load(db, rollout_id).await
}

pub(super) mod auto;
mod batch;
mod cadence;
#[cfg(test)]
pub(crate) use cadence::reason as cadence_reason;
pub(super) mod web;
mod worker;
pub(crate) use web::{
    cancel_rollout, create_rollout, get_rollout, list_rollouts, resume_rollout, step_rollout,
};
pub(crate) use worker::spawn;

#[cfg(test)]
mod tests {
    use super::persistence::create;
    use super::*;
    use sqlx::sqlite::{SqliteConnectOptions, SqlitePoolOptions};
    use std::collections::HashSet;
    use std::str::FromStr;

    fn target(device_id: i64, site: i64, kind: Kind, ip: &str) -> Target {
        Target {
            device_id,
            site_id: site,
            kind,
            ip: IpAddr::from_str(ip).unwrap(),
            parent_ip: None,
            family: "tna-30x".into(),
            vendor: "tachyon".into(),
            model: "TNA-301".into(),
            sha256: "a".repeat(64),
            starting_version: "1.15.0.55170".into(),
            version: "1.15.1.55177".into(),
        }
    }
    fn evidence() -> Vec<Evidence> {
        vec![Evidence {
            vendor: "tachyon".into(),
            model: "TNA-301".into(),
            sha256: "a".repeat(64),
            target_version: "1.15.1.55177".into(),
        }]
    }
    async fn pool() -> SqlitePool {
        let pool = SqlitePoolOptions::new()
            .max_connections(1)
            .connect_with(
                SqliteConnectOptions::new()
                    .filename(":memory:")
                    .create_if_missing(true),
            )
            .await
            .unwrap();
        sqlx::migrate!().run(&pool).await.unwrap();
        sqlx::query(
            "INSERT INTO firmware_artifacts (sha256, filename, size) VALUES (?, 'test.bin', 1)",
        )
        .bind("a".repeat(64))
        .execute(&pool)
        .await
        .unwrap();
        pool
    }
    async fn attempt(db: &SqlitePool, device_id: i64, state: &str) -> i64 {
        sqlx::query_scalar(
            "INSERT INTO firmware_attempts (device_id, artifact_sha256, model, starting_version, target_version, state) \
             VALUES (?, ?, 'TNA-301', '1.15.1.55177', '1.15.1.55177', ?) RETURNING id",
        )
        .bind(device_id)
        .bind("a".repeat(64))
        .bind(state)
        .fetch_one(db)
        .await
        .unwrap()
    }
    fn fleet() -> Vec<Target> {
        vec![
            target(3, 1, Kind::Switch, "192.0.2.3"),
            target(2, 1, Kind::Ap, "192.0.2.2"),
            target(1, 1, Kind::Cpe, "192.0.2.10"),
            target(4, 1, Kind::Cpe, "192.0.2.9"),
            target(5, 2, Kind::Ap, "192.0.2.20"),
        ]
    }
    async fn started_rollout(db: &SqlitePool) -> i64 {
        let id = create(
            db,
            "verify",
            9_999,
            1,
            &evidence(),
            &HashSet::new(),
            fleet(),
        )
        .await
        .unwrap();
        assert_eq!(
            next_dispatch(db, id, 100, false, true).await.unwrap(),
            Decision::Dispatch { device_id: 4 }
        );
        id
    }

    #[tokio::test]
    async fn cancelling_a_version_mismatch_allows_the_next_attempt() {
        for (linked, restart) in [(true, false), (false, false), (true, true), (false, true)] {
            let db = pool().await;
            let id = started_rollout(&db).await;
            let held = attempt(&db, 4, "held").await;
            let unrelated = attempt(&db, 1, "held").await;
            let interrupted = attempt(&db, 2, "failed").await;
            sqlx::query("UPDATE firmware_attempts SET outcome='interrupted_by_restart' WHERE id=?")
                .bind(interrupted)
                .execute(&db)
                .await
                .unwrap();
            sqlx::query("UPDATE firmware_attempts SET outcome='version_mismatch' WHERE id=?")
                .bind(held)
                .execute(&db)
                .await
                .unwrap();
            record_result(
                &db,
                id,
                4,
                linked.then_some(held),
                false,
                Some("version_mismatch"),
            )
            .await
            .unwrap();
            if !linked {
                sqlx::raw_sql(
                    "INSERT INTO users(id,username,password_hash,role) VALUES (1,'operator','','admin');
                     INSERT INTO hardware_keys(id,user_id,credential_id,public_key_sec1,label)
                       VALUES (1,1,x'01',x'02','key');
                     INSERT INTO armed_grants(id,plan_digest,window_key,key_id,user_id,sign_count,armed_at,expires_at)
                       VALUES (1,'digest','verify',1,1,1,1,10);",
                ).execute(&db).await.unwrap();
                sqlx::query("INSERT INTO armed_grant_dispatch_bindings(grant_id,job_kind,job_id) VALUES (1,'firmware_rollout',?)")
                    .bind(id).execute(&db).await.unwrap();
                sqlx::query("UPDATE firmware_attempts SET grant_id=1 WHERE id=?")
                    .bind(held)
                    .execute(&db)
                    .await
                    .unwrap();
            }
            let pending = || {
                sqlx::query_scalar::<_, bool>(concat!(
                    "SELECT ",
                    super::super::leases::pending_firmware_recovery!("?1")
                ))
            };
            assert!(pending().bind(4).fetch_one(&db).await.unwrap());
            if restart {
                sqlx::query("UPDATE firmware_rollouts SET status='cancelled' WHERE id=?")
                    .bind(id)
                    .execute(&db)
                    .await
                    .unwrap();
                super::super::leases::reconcile(&db).await.unwrap();
            } else {
                assert_eq!(cancel(&db, id).await.unwrap().status, Status::Cancelled);
            }
            let cleared = Attempt::load(&db, held).await.unwrap();
            assert_eq!(cleared.state, AttemptState::Failed);
            assert_eq!(cleared.outcome.as_deref(), Some("held_cancelled"));
            assert_eq!(
                Attempt::load(&db, unrelated).await.unwrap().state,
                AttemptState::Held
            );
            assert!(pending().bind(2).fetch_one(&db).await.unwrap());
            let eligible = !pending().bind(4).fetch_one(&db).await.unwrap();
            let next = create(
                &db,
                "verify",
                9_999,
                1,
                &evidence(),
                &HashSet::new(),
                fleet(),
            )
            .await
            .unwrap();
            assert_eq!(
                next_dispatch(&db, next, 100, false, eligible)
                    .await
                    .unwrap(),
                Decision::Dispatch { device_id: 4 }
            );
            let new_attempt = attempt(&db, 4, "eligible").await;
            assert_ne!(new_attempt, held);
        }
    }

    #[tokio::test]
    async fn restart_fails_activation_and_holds_rollout_once() {
        let db = pool().await;
        let id = started_rollout(&db).await;
        let active = attempt(&db, 4, "activating").await;
        sqlx::query(
            "UPDATE firmware_rollout_devices SET attempt_id=? WHERE rollout_id=? AND device_id=4",
        )
        .bind(active)
        .bind(id)
        .execute(&db)
        .await
        .unwrap();
        sqlx::raw_sql(
            "INSERT INTO queue_jobs VALUES(1,'firmware-attempt-1','1','claimed',0,0);
            INSERT INTO queue_site_leases VALUES('1',1,'firmware-attempt-1',1000,1);",
        )
        .execute(&db)
        .await
        .unwrap();
        for _ in 0..2 {
            crate::firmware::leases::reconcile(&db).await.unwrap();
        }
        let rollout = load(&db, id).await.unwrap();
        assert_eq!(rollout.status, Status::Held);
        assert_eq!(
            rollout.held_reason.as_deref(),
            Some("interrupted_by_restart")
        );
        assert_eq!(rollout.held_device_id, Some(4));
        let failed = Attempt::load(&db, active).await.unwrap();
        assert_eq!(failed.state, AttemptState::Failed);
        assert_eq!(failed.outcome.as_deref(), Some("interrupted_by_restart"));
        assert_eq!(
            sqlx::query_scalar::<_, String>(
                "SELECT status FROM firmware_rollout_devices WHERE attempt_id=?"
            )
            .bind(active)
            .fetch_one(&db)
            .await
            .unwrap(),
            "held"
        );
        assert!(matches!(
            resume(&db, id, "resume").await,
            Err(RolloutError::Transition)
        ));
        assert!(
            crate::firmware::leases::Recovery::pending(&db, active)
                .await
                .unwrap()
                .is_some()
        );
        assert_eq!(sqlx::query_scalar::<_,i64>("SELECT count(*) FROM audit_events WHERE action='firmware.attempt.interrupted_by_restart'").fetch_one(&db).await.unwrap(),1);
        attempt(&db, 4, "eligible").await;
    }

    #[tokio::test]
    async fn success_without_attempt_holds_rollout() {
        let db = pool().await;
        let id = started_rollout(&db).await;
        let rollout = record_result(&db, id, 4, None, true, None).await.unwrap();
        assert_eq!(rollout.status, Status::Held);
        assert_eq!(rollout.held_reason.as_deref(), Some("unverified_attempt"));
    }

    #[tokio::test]
    async fn success_with_attempt_for_another_device_holds_rollout() {
        let db = pool().await;
        let id = started_rollout(&db).await;
        let attempt_id = attempt(&db, 99, "succeeded").await;
        let rollout = record_result(&db, id, 4, Some(attempt_id), true, None)
            .await
            .unwrap();
        assert_eq!(rollout.status, Status::Held);
        assert_eq!(rollout.held_reason.as_deref(), Some("unverified_attempt"));
    }

    #[tokio::test]
    async fn success_with_unfinished_attempt_holds_rollout() {
        let db = pool().await;
        let id = started_rollout(&db).await;
        let attempt_id = attempt(&db, 4, "verifying").await;
        let rollout = record_result(&db, id, 4, Some(attempt_id), true, None)
            .await
            .unwrap();
        assert_eq!(rollout.status, Status::Held);
        assert_eq!(rollout.held_reason.as_deref(), Some("unverified_attempt"));
    }

    #[tokio::test]
    async fn success_with_succeeded_attempt_marks_member_succeeded() {
        let db = pool().await;
        let id = started_rollout(&db).await;
        let attempt_id = attempt(&db, 4, "succeeded").await;
        let rollout = record_result(&db, id, 4, Some(attempt_id), true, None)
            .await
            .unwrap();
        assert_eq!(rollout.status, Status::Running);
        let status: String = sqlx::query_scalar(
            "SELECT status FROM firmware_rollout_devices WHERE rollout_id=? AND device_id=4",
        )
        .bind(id)
        .fetch_one(&db)
        .await
        .unwrap();
        assert_eq!(status, "succeeded");
    }

    #[test]
    fn serial_order_is_per_site_cpe_ap_switch_then_ip() {
        let mut targets = fleet();
        serial_order(&mut targets);
        let ids: Vec<i64> = targets.iter().map(|t| t.device_id).collect();
        assert_eq!(ids, vec![4, 1, 2, 3, 5]);
    }

    #[test]
    fn pending_attempt_needs_proof_failed_may_retry() {
        assert!(attempt_needs_proof(AttemptState::Staging));
        assert!(attempt_needs_proof(AttemptState::Verifying));
        assert!(attempt_needs_proof(AttemptState::Succeeded));
        assert!(!attempt_needs_proof(AttemptState::Failed));
    }

    #[tokio::test]
    async fn create_fails_closed_without_evidence_or_held_family() {
        let pool = pool().await;
        for (vendor, family, model) in [
            ("cambium", "epmp", "ePMP3000"),
            ("ubiquiti", "wave", "Wave-AP"),
        ] {
            let mut gated = target(9, 1, Kind::Ap, "192.0.2.9");
            gated.vendor = vendor.into();
            gated.family = family.into();
            gated.model = model.into();
            let matching_evidence = [Evidence {
                vendor: vendor.into(),
                model: model.into(),
                sha256: gated.sha256.clone(),
                target_version: gated.version.clone(),
            }];
            let err = create(
                &pool,
                "w",
                9_999,
                1,
                &matching_evidence,
                &HashSet::new(),
                vec![gated],
            )
            .await;
            assert!(matches!(err, Err(RolloutError::Empty)));
        }
        let err = create(
            &pool,
            "w",
            9_999,
            1,
            &evidence(),
            &HashSet::from(["tna-30x".to_string()]),
            fleet(),
        )
        .await;
        assert!(matches!(err, Err(RolloutError::Empty)));
    }

    #[tokio::test]
    async fn unproven_tachyon_models_are_not_members_and_do_not_stop_the_queue() {
        let pool = pool().await;
        let mut promoted = target(2, 1, Kind::Cpe, "192.0.2.2");
        promoted.model = "TNA-303L-65".into();
        assert!(family_proven(&promoted, false));

        let unproven = ["TNA-303L-65-LIB", "TNA-305A", "TNA-305X", "TNS-100"];
        let mut targets = vec![target(1, 1, Kind::Cpe, "192.0.2.10")];
        let mut proof = evidence();
        for (id, model) in (10..).zip(unproven) {
            let mut gated = target(id, 1, Kind::Cpe, &format!("192.0.2.{id}"));
            gated.model = model.into();
            assert!(!family_proven(&gated, false), "{model}");
            assert!(family_proven(&gated, true), "{model} in bench mode");
            proof.push(Evidence {
                model: model.into(),
                ..evidence().remove(0)
            });
            targets.push(gated);
        }
        let id = create(&pool, "w", 9_999, 1, &proof, &HashSet::new(), targets)
            .await
            .unwrap();
        let members: Vec<i64> = sqlx::query_scalar(
            "SELECT device_id FROM firmware_rollout_devices WHERE rollout_id=? ORDER BY position",
        )
        .bind(id)
        .fetch_all(&pool)
        .await
        .unwrap();
        assert_eq!(members, vec![1]);
        assert_eq!(
            next_dispatch(&pool, id, 100, false, true).await.unwrap(),
            Decision::Dispatch { device_id: 1 }
        );
        let attempt_id = attempt(&pool, 1, "succeeded").await;
        record_result(&pool, id, 1, Some(attempt_id), true, None)
            .await
            .unwrap();
        assert_eq!(
            next_dispatch(&pool, id, 100, false, true).await.unwrap(),
            Decision::Complete
        );

        let only_unproven = {
            let mut gated = target(20, 1, Kind::Cpe, "192.0.2.20");
            gated.model = "TNA-303L-65-LIB".into();
            vec![gated]
        };
        assert!(matches!(
            create(
                &pool,
                "w2",
                9_999,
                1,
                &proof,
                &HashSet::new(),
                only_unproven
            )
            .await,
            Err(RolloutError::Empty)
        ));
    }

    #[tokio::test]
    async fn holds_at_first_failure_and_resume_retries_same_device_first() {
        let pool = pool().await;
        let id = create(&pool, "w1", 9_999, 1, &evidence(), &HashSet::new(), fleet())
            .await
            .unwrap();
        assert_eq!(
            next_dispatch(&pool, id, 100, false, true).await.unwrap(),
            Decision::Dispatch { device_id: 4 }
        );
        let held = record_result(&pool, id, 4, None, false, Some("flash failed"))
            .await
            .unwrap();
        assert_eq!(held.status, Status::Held);
        assert_eq!(held.held_device_id, Some(4));
        // No later dispatch while held.
        assert!(matches!(
            next_dispatch(&pool, id, 100, false, true).await.unwrap(),
            Decision::Held {
                device_id: Some(4),
                ..
            }
        ));
        // Non-head result is rejected.
        assert!(matches!(
            record_result(&pool, id, 1, None, true, None).await,
            Err(RolloutError::Stale)
        ));
        // Resume: same key repeat is an idempotent no-op.
        let resumed = resume(&pool, id, "op-1").await.unwrap();
        assert_eq!(resumed.status, Status::Running);
        assert_eq!(
            resume(&pool, id, "op-1").await.unwrap().status,
            Status::Running
        );
        assert_eq!(
            next_dispatch(&pool, id, 100, false, true).await.unwrap(),
            Decision::Dispatch { device_id: 4 }
        );
        // Finish the serial order to completion.
        for device in [4, 1, 2, 3, 5] {
            if device != 4 {
                assert_eq!(
                    next_dispatch(&pool, id, 100, false, true).await.unwrap(),
                    Decision::Dispatch { device_id: device }
                );
            }
            let attempt_id = attempt(&pool, device, "succeeded").await;
            record_result(&pool, id, device, Some(attempt_id), true, None)
                .await
                .unwrap();
        }
        assert_eq!(load(&pool, id).await.unwrap().status, Status::Complete);
        assert_eq!(
            next_dispatch(&pool, id, 100, false, true).await.unwrap(),
            Decision::Complete
        );
    }

    #[tokio::test]
    async fn resume_resets_every_failed_member_after_parallel_failures() {
        let pool = pool().await;
        let id = create(
            &pool,
            "parallel",
            9_999,
            2,
            &evidence(),
            &HashSet::new(),
            fleet(),
        )
        .await
        .unwrap();
        sqlx::query("UPDATE firmware_rollouts SET status='held', held_device_id=4, held_reason='failed' WHERE id=?")
            .bind(id).execute(&pool).await.unwrap();
        sqlx::query("UPDATE firmware_rollout_devices SET status='failed' WHERE rollout_id=? AND device_id IN (4,1)")
            .bind(id).execute(&pool).await.unwrap();
        resume(&pool, id, "parallel-resume").await.unwrap();
        let failures: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM firmware_rollout_devices WHERE rollout_id=? AND status='failed'",
        )
        .bind(id)
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(failures, 0);
    }

    #[tokio::test]
    async fn stop_and_cutoff_freeze_before_dispatch() {
        let pool = pool().await;
        let id = create(&pool, "w2", 1_000, 1, &evidence(), &HashSet::new(), fleet())
            .await
            .unwrap();
        assert_eq!(
            next_dispatch(&pool, id, 100, true, true).await.unwrap(),
            Decision::Held {
                device_id: Some(4),
                reason: "stop".into()
            }
        );
        let id = create(&pool, "w3", 1_000, 1, &evidence(), &HashSet::new(), fleet())
            .await
            .unwrap();
        assert_eq!(
            next_dispatch(&pool, id, 1_000, false, true).await.unwrap(),
            Decision::Held {
                device_id: Some(4),
                reason: "cutoff".into()
            }
        );
        assert_eq!(
            next_dispatch(&pool, id, 100, false, true)
                .await
                .unwrap()
                .clone(),
            Decision::Held {
                device_id: Some(4),
                reason: "cutoff".into()
            }
        );
        assert!(matches!(
            resume(&pool, id, "after-cutoff").await,
            Err(RolloutError::Transition)
        ));
        let id = create(&pool, "w4", 1_000, 1, &evidence(), &HashSet::new(), fleet())
            .await
            .unwrap();
        assert!(
            matches!(next_dispatch(&pool, id, 100, false, false).await.unwrap(), Decision::Held { reason, .. } if reason == "ineligible")
        );
        cancel(&pool, id).await.unwrap();
        assert_eq!(
            next_dispatch(&pool, id, 100, false, true).await.unwrap(),
            Decision::Cancelled
        );
    }

    #[tokio::test]
    async fn holds_when_eligibility_changes_between_devices() {
        let pool = pool().await;
        let id = create(&pool, "w5", 1_000, 1, &evidence(), &HashSet::new(), fleet())
            .await
            .unwrap();
        assert_eq!(
            next_dispatch(&pool, id, 100, false, true).await.unwrap(),
            Decision::Dispatch { device_id: 4 }
        );
        let attempt_id = attempt(&pool, 4, "succeeded").await;
        record_result(&pool, id, 4, Some(attempt_id), true, None)
            .await
            .unwrap();
        assert_eq!(
            next_dispatch(&pool, id, 100, false, false).await.unwrap(),
            Decision::Held {
                device_id: Some(1),
                reason: "ineligible".into()
            }
        );
        assert_eq!(
            next_dispatch(&pool, id, 100, false, true).await.unwrap(),
            Decision::Held {
                device_id: Some(1),
                reason: "ineligible".into()
            }
        );
    }

    #[tokio::test]
    async fn scheduled_rollout_refuses_before_start_and_dispatches_at_exact_start() {
        let pool = pool().await;
        // 03:00 CT window in UTC ms: start 9_000, cutoff 9_000 + 45min.
        let id = create_scheduled(
            &pool,
            "sched:2026-12-15T03:00..04:00@America/Chicago",
            11_700,
            3,
            true,
            Some(9_000),
            &evidence(),
            &HashSet::new(),
            fleet(),
        )
        .await
        .unwrap();
        // 02:59 CT: refused, rollout stays queued, nothing held or failed.
        assert!(matches!(
            next_dispatch(&pool, id, 8_999, false, true).await,
            Err(RolloutError::NotYetOpen)
        ));
        let rollout = load(&pool, id).await.unwrap();
        assert_eq!(rollout.status, Status::Queued);
        assert!(rollout.scheduled);
        assert_eq!(rollout.start_utc_ms, Some(9_000));
        // Exact start instant is allowed.
        assert_eq!(
            next_dispatch(&pool, id, 9_000, false, true).await.unwrap(),
            Decision::Dispatch { device_id: 4 }
        );
    }

    #[tokio::test]
    async fn plan_digest_binds_window_start_cutoff_and_scheduled_flag() {
        // Each variant gets its own fresh database so the rollout id is
        // identical; only scheduled, start, or cutoff can differ.
        let manual_pool = pool().await;
        let manual = create(
            &manual_pool,
            "w",
            9_999,
            1,
            &evidence(),
            &HashSet::new(),
            fleet(),
        )
        .await
        .unwrap();
        let scheduled_pool = pool().await;
        let scheduled = create_scheduled(
            &scheduled_pool,
            "w",
            9_999,
            1,
            true,
            Some(1_000),
            &evidence(),
            &HashSet::new(),
            fleet(),
        )
        .await
        .unwrap();
        let other_start_pool = pool().await;
        let other_start = create_scheduled(
            &other_start_pool,
            "w",
            9_999,
            1,
            true,
            Some(2_000),
            &evidence(),
            &HashSet::new(),
            fleet(),
        )
        .await
        .unwrap();
        let other_cutoff_pool = pool().await;
        let other_cutoff = create_scheduled(
            &other_cutoff_pool,
            "w",
            8_888,
            1,
            true,
            Some(1_000),
            &evidence(),
            &HashSet::new(),
            fleet(),
        )
        .await
        .unwrap();
        let digests = [
            load(&manual_pool, manual).await.unwrap().plan_digest,
            load(&scheduled_pool, scheduled).await.unwrap().plan_digest,
            load(&other_start_pool, other_start)
                .await
                .unwrap()
                .plan_digest,
            load(&other_cutoff_pool, other_cutoff)
                .await
                .unwrap()
                .plan_digest,
        ];
        assert_ne!(digests[0], digests[1]);
        assert_ne!(digests[1], digests[2]);
        assert_ne!(digests[1], digests[3]);
        assert!(digests.iter().all(|d| d.len() == 64));
    }

    #[tokio::test]
    async fn concurrent_step_calls_dispatch_the_head_device_once() {
        let pool = pool().await;
        let id = create(
            &pool,
            "race",
            9_999,
            1,
            &evidence(),
            &HashSet::new(),
            fleet(),
        )
        .await
        .unwrap();
        let (first, second) = tokio::join!(
            next_dispatch(&pool, id, 100, false, true),
            next_dispatch(&pool, id, 100, false, true),
        );
        let dispatched = [first, second]
            .iter()
            .filter(|r| matches!(r, Ok(Decision::Dispatch { device_id: 4 })))
            .count();
        assert_eq!(dispatched, 1);
    }
}
