//! Post-soak bounded topology-safe parallel firmware rollout waves.
//!
//! Enforces:
//! - Canary / soak (`ramp_ordinal == 1`) is always strictly serial (`max_concurrent == 1`).
//! - Post-soak (`ramp_ordinal >= 2`) permits `1..=MAX_WAVE_CONCURRENCY` concurrent targets
//!   across distinct live sites, with at most ONE active target per live `site_id`.
//! - Each live site runs CPEs, then APs, then switches in rollout position order
//!   within each role. An AP waits for every unfinished live child in the rollout.
//! - Any failure in a wave immediately holds the rollout while letting sibling in-flight
//!   attempts record their verified terminal results cleanly.

use std::collections::HashMap;

use axum::{Json, http::StatusCode};
use jiff::Timestamp;
use serde_json::{Value, json};
use sqlx::SqlitePool;
use tokio::task::JoinSet;

use super::{
    Rollout, RolloutError, Status, hold, hold_ineligible, load, not_yet_open,
    persistence::release_weather_claim,
};
use crate::{
    auth::Admin,
    firmware::{
        Store,
        attempt::State as AttemptState,
        concurrency::MAX_WAVE_CONCURRENCY,
        dispatch::{self, CreateAttempt, RolloutArm},
    },
};

mod live;

pub(super) use live::{claim_wave, record_wave_result, select_wave_candidates};

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct WaveCandidate {
    pub device_id: i64,
    pub site_id: i64,
    pub sha256: String,
    pub starting_version: String,
    pub target_version: String,
}

/// Atomically bind the hardware `YubiKey` grant once before spawning concurrent wave tasks.
pub(super) async fn bind_wave_grant(
    db: &SqlitePool,
    rollout: &Rollout,
) -> Result<(), RolloutError> {
    let mut tx = db.begin_with("BEGIN IMMEDIATE").await?;
    crate::arming::bind_dispatch_grant(
        &mut tx,
        &rollout.plan_digest,
        &rollout.window_key,
        crate::arming::DispatchJobKind::FirmwareRollout,
        rollout.id,
        rollout.status == Status::Queued,
    )
    .await
    .map_err(|_| RolloutError::Transition)?;
    tx.commit().await?;
    Ok(())
}

/// The hold reason when a member task ends without a result.
const TASK_FAILED: &str = "wave_task_failed";

async fn record_wave_join_error(
    db: &SqlitePool,
    rollout_id: i64,
    device_id: i64,
) -> Result<(), RolloutError> {
    let mut tx = db.begin_with("BEGIN IMMEDIATE").await?;
    sqlx::query(
        "UPDATE firmware_rollout_devices SET status='held', result_reason=? \
         WHERE rollout_id=? AND device_id=? AND status='in_flight'",
    )
    .bind(TASK_FAILED)
    .bind(rollout_id)
    .bind(device_id)
    .execute(&mut *tx)
    .await?;
    sqlx::query(
        "UPDATE firmware_rollouts SET status='held', \
         held_device_id=COALESCE(held_device_id, ?), \
         held_reason=COALESCE(held_reason, ?), \
         updated_at=strftime('%Y-%m-%dT%H:%M:%fZ','now') \
         WHERE id=? AND status IN ('queued','running','held')",
    )
    .bind(device_id)
    .bind(TASK_FAILED)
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
    admission: &dispatch::Admission,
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
    if rollout.scheduled {
        return Err((
            StatusCode::CONFLICT,
            Json(json!({"detail": "Scheduled firmware rollouts run one device at a time."})),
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
    let now_utc_ms = Timestamp::now().as_millisecond();
    if not_yet_open(&rollout, now_utc_ms) {
        return Err((
            StatusCode::CONFLICT,
            Json(json!({"detail": "Scheduled maintenance window has not opened yet."})),
        ));
    }
    let candidates = select_wave_candidates(&store.database, id, max_concurrent)
        .await
        .map_err(|error| err_response(&error))?;
    let Some(first_candidate) = candidates.first() else {
        return Ok(());
    };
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
    if rollout.scheduled {
        super::present::check_dispatch_weather(store).await?;
    }
    if rollout.status == Status::Queued && !super::web::plan_artifacts_ready(store, &rollout).await
    {
        hold_ineligible(
            &store.database,
            id,
            first_candidate.device_id,
            super::ARTIFACTS_NOT_READY,
        )
        .await
        .map_err(|error| err_response(&error))?;
        return Ok(());
    }
    let mut eligible = Vec::with_capacity(candidates.len());
    for candidate in candidates {
        if let Err(rejection) = dispatch::check_head(
            store,
            id,
            candidate.device_id,
            &candidate.sha256,
            &candidate.starting_version,
            &candidate.target_version,
        )
        .await
        {
            hold_ineligible(&store.database, id, candidate.device_id, &rejection)
                .await
                .map_err(|error| err_response(&error))?;
            return Ok(());
        }
        eligible.push(candidate);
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
        let admission = admission.clone();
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
                &admission,
            )
            .await;
            (device_id, result)
        });
        task_devices.insert(handle.id(), device_id);
    }

    finish_wave(&store.database, id, tasks, task_devices).await
}

type WaveResult = Result<crate::firmware::attempt::Attempt, (StatusCode, Json<Value>)>;

async fn finish_wave(
    db: &SqlitePool,
    id: i64,
    mut tasks: JoinSet<(i64, WaveResult)>,
    mut task_devices: HashMap<tokio::task::Id, i64>,
) -> Result<(), (StatusCode, Json<Value>)> {
    let mut first_error: Option<(StatusCode, Json<Value>)> = None;
    while let Some(joined) = tasks.join_next_with_id().await {
        let result = async {
            match joined {
                Ok((task_id, (device_id, Ok(attempt)))) => {
                    task_devices.remove(&task_id);
                    let succeeded = attempt.state == AttemptState::Succeeded;
                    let reason = attempt
                        .outcome
                        .as_deref()
                        .or_else(|| Some(attempt.state.as_str()));
                    record_wave_result(db, id, device_id, Some(attempt.id), succeeded, reason)
                        .await
                        .map_err(|error| err_response(&error))?;
                    Ok(())
                }
                Ok((task_id, (device_id, Err((status, body))))) => {
                    task_devices.remove(&task_id);
                    if body.0["weather_hold"].as_bool() == Some(true) {
                        release_weather_claim(db, id, device_id, false)
                            .await
                            .map_err(|error| err_response(&error))?;
                        return Err((status, body));
                    }
                    let reason = body
                        .0
                        .get("detail")
                        .and_then(Value::as_str)
                        .unwrap_or("dispatch_failed");
                    record_wave_result(db, id, device_id, None, false, Some(reason))
                        .await
                        .map_err(|error| err_response(&error))?;
                    hold(db, id, Some(device_id), reason)
                        .await
                        .map_err(|error| err_response(&error))?;
                    Err((status, body))
                }
                Err(join_err) => {
                    if let Some(device_id) = task_devices.remove(&join_err.id()) {
                        record_wave_join_error(db, id, device_id)
                            .await
                            .map_err(|error| err_response(&error))?;
                    }
                    Err((
                        StatusCode::INTERNAL_SERVER_ERROR,
                        Json(json!({"detail": "Firmware wave task failed."})),
                    ))
                }
            }
        }
        .await;
        if let Err(error) = result
            && first_error
                .as_ref()
                .is_none_or(|(_, body)| body.0["weather_hold"].as_bool() == Some(true))
        {
            first_error = Some(error);
        }
    }
    for device_id in task_devices.into_values() {
        record_wave_join_error(db, id, device_id)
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
        RolloutError::Transition
        | RolloutError::Stale
        | RolloutError::NotYetOpen
        | RolloutError::Attempt(_) => StatusCode::CONFLICT,
        RolloutError::Database(sqlx::Error::RowNotFound) => StatusCode::NOT_FOUND,
        RolloutError::Database(_) => StatusCode::INTERNAL_SERVER_ERROR,
    };
    (status, Json(json!({"detail": error.to_string()})))
}

#[cfg(test)]
mod tests {
    use std::collections::HashSet;

    use super::*;
    use crate::firmware::rollout::persistence::create;
    use crate::firmware::rollout::{Evidence, Kind, Target};

    async fn test_db() -> Result<SqlitePool, Box<dyn std::error::Error>> {
        let pool = sqlx::sqlite::SqlitePoolOptions::new()
            .max_connections(1)
            .connect("sqlite::memory:")
            .await?;
        crate::bootstrap::storage::MIGRATIONS.run(&pool).await?;
        Ok(pool)
    }

    fn roam_evidence() -> Vec<Evidence> {
        vec![Evidence {
            vendor: "tachyon".into(),
            model: "TNA-301".into(),
            sha256: "a".repeat(64),
            target_version: "1.15.2.55273".into(),
        }]
    }

    async fn seed_device(
        db: &SqlitePool,
        id: i64,
        ip: &str,
        site: i64,
        role: &str,
        parent: Option<i64>,
    ) -> Result<(), Box<dyn std::error::Error>> {
        sqlx::query("INSERT OR IGNORE INTO sites (id, name) VALUES (?, ?)")
            .bind(site)
            .bind(format!("site-{site}"))
            .execute(db)
            .await?;
        let secret = format!("secret-{id}");
        sqlx::query("INSERT INTO secret_versions VALUES (?, 1, 'pending', 1, '')")
            .bind(&secret)
            .execute(db)
            .await?;
        sqlx::query(
            "INSERT INTO devices (id, ip, site_id, vendor, model, role, parent_device_id, \
             secret_id, secret_version) VALUES (?, ?, ?, 'tachyon', 'TNA-301', ?, ?, ?, 1)",
        )
        .bind(id)
        .bind(ip)
        .bind(site)
        .bind(role)
        .bind(parent)
        .bind(secret)
        .execute(db)
        .await?;
        Ok(())
    }

    async fn set_member_status(
        db: &SqlitePool,
        rollout: i64,
        device: i64,
        status: &str,
    ) -> Result<(), Box<dyn std::error::Error>> {
        sqlx::query(
            "UPDATE firmware_rollout_devices SET status=? WHERE rollout_id=? AND device_id=?",
        )
        .bind(status)
        .bind(rollout)
        .bind(device)
        .execute(db)
        .await?;
        Ok(())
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
    async fn snooze_after_selection_blocks_wave_and_serial_claims_until_resume()
    -> Result<(), Box<dyn std::error::Error>> {
        let db = test_db().await?;
        seed_device(&db, 2, "10.0.1.1", 10, "ap", None).await?;
        let id = create(
            &db,
            "snooze",
            9_999_999_999_999,
            2,
            &roam_evidence(),
            &HashSet::new(),
            vec![target(2, 10, Kind::Ap, "10.0.1.1")],
        )
        .await?;
        let wave = select_wave_candidates(&db, id, 2).await?;
        assert_eq!(wave.len(), 1);
        sqlx::query("UPDATE sites SET firmware_snooze_until=unixepoch()+604800 WHERE id=10")
            .execute(&db)
            .await?;
        assert_eq!(
            claim_wave(&db, id, 2, &wave).await?,
            Vec::<WaveCandidate>::new()
        );
        assert_eq!(
            super::super::next_dispatch(&db, id, 1, false, true).await?,
            super::super::Decision::Snoozed
        );
        sqlx::query("UPDATE sites SET firmware_snooze_until=NULL WHERE id=10")
            .execute(&db)
            .await?;
        assert_eq!(claim_wave(&db, id, 2, &wave).await?, wave);
        Ok(())
    }

    #[tokio::test]
    async fn finish_wave_releases_weather_held_claim() -> Result<(), Box<dyn std::error::Error>> {
        let db = test_db().await?;
        seed_device(&db, 2, "192.0.2.2", 10, "ap", None).await?;
        let id = create(
            &db,
            "weather-hold",
            9_999_999_999_999,
            2,
            &roam_evidence(),
            &HashSet::new(),
            vec![target(2, 10, Kind::Ap, "192.0.2.2")],
        )
        .await?;
        let wave = select_wave_candidates(&db, id, 2).await?;
        assert_eq!(claim_wave(&db, id, 2, &wave).await?.len(), 1);
        let mut tasks = JoinSet::new();
        let handle = tasks.spawn(async {
            (
                2,
                Err(crate::weather::hold_response(crate::weather::UNAVAILABLE)),
            )
        });
        let error = finish_wave(&db, id, tasks, HashMap::from([(handle.id(), 2)]))
            .await
            .unwrap_err();
        assert_eq!(error.0, StatusCode::CONFLICT);
        assert_eq!(error.1.0["weather_hold"], true);
        let rollout = load(&db, id).await?;
        assert_eq!(rollout.status, Status::Running);
        assert_eq!(rollout.held_reason, None);
        assert_eq!(claim_wave(&db, id, 2, &wave).await?, wave);
        Ok(())
    }

    #[tokio::test]
    async fn successful_wave_keeps_rollout_running_for_next_wave()
    -> Result<(), Box<dyn std::error::Error>> {
        let db = test_db().await?;
        seed_device(&db, 2, "10.0.1.1", 10, "ap", None).await?;
        seed_device(&db, 3, "10.0.2.2", 20, "ap", None).await?;
        seed_device(&db, 1, "10.0.2.1", 20, "cpe", Some(3)).await?;
        let id = create(
            &db,
            "two-waves",
            9_999_999_999_999,
            2,
            &roam_evidence(),
            &HashSet::new(),
            vec![
                target(2, 10, Kind::Ap, "10.0.1.1"),
                target(1, 20, Kind::Cpe, "10.0.2.1"),
            ],
        )
        .await?;
        let stale = select_wave_candidates(&db, id, 2).await?;
        assert_eq!(stale[0].device_id, 2);
        sqlx::query("UPDATE devices SET parent_device_id=2 WHERE id=1")
            .execute(&db)
            .await?;
        assert_eq!(
            claim_wave(&db, id, 2, &stale[..1]).await?,
            Vec::<WaveCandidate>::new()
        );
        sqlx::query("UPDATE devices SET site_id=10 WHERE id=1")
            .execute(&db)
            .await?;
        let first = select_wave_candidates(&db, id, 2).await?;
        assert_eq!(first, vec![wave_candidate(1, 10)]);
        assert_eq!(claim_wave(&db, id, 2, &first).await?, first);
        sqlx::query(
            "INSERT INTO firmware_artifacts (sha256,filename,size) VALUES (?, 'test.bin',1)",
        )
        .bind("a".repeat(64))
        .execute(&db)
        .await?;
        let attempt_id = sqlx::query(
            "INSERT INTO firmware_attempts
             (device_id, artifact_sha256, model, starting_version, target_version, state)
             VALUES (1, ?, 'TNA-301', '1.15.0.54000', '1.15.2.55273', 'succeeded')",
        )
        .bind("a".repeat(64))
        .execute(&db)
        .await?
        .last_insert_rowid();
        let attempt = crate::firmware::attempt::Attempt::load(&db, attempt_id).await?;
        let mut tasks = JoinSet::new();
        let handle = tasks.spawn(async move { (1, Ok(attempt)) });
        assert!(
            finish_wave(&db, id, tasks, HashMap::from([(handle.id(), 1)]))
                .await
                .is_ok()
        );
        let rollout = load(&db, id).await?;
        assert_eq!(rollout.status, Status::Running);
        assert_eq!(rollout.held_reason, None);
        let second = select_wave_candidates(&db, id, 2).await?;
        assert_eq!(second, vec![wave_candidate(2, 10)]);
        assert_eq!(claim_wave(&db, id, 2, &second).await?, second);
        Ok(())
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

    #[tokio::test]
    async fn roamed_cpe_respects_live_site_lease_and_does_not_collide()
    -> Result<(), Box<dyn std::error::Error>> {
        let db = test_db().await?;
        seed_device(&db, 2, "10.0.1.1", 10, "ap", None).await?;
        seed_device(&db, 1, "10.0.1.2", 10, "cpe", Some(2)).await?;
        seed_device(&db, 4, "10.0.2.1", 20, "ap", None).await?;
        seed_device(&db, 3, "10.0.2.2", 20, "cpe", Some(4)).await?;
        let id = create(
            &db,
            "roam-lease",
            9_999_999_999_999,
            2,
            &roam_evidence(),
            &HashSet::new(),
            vec![
                target(1, 10, Kind::Cpe, "10.0.1.2"),
                target(2, 10, Kind::Ap, "10.0.1.1"),
                target(3, 20, Kind::Cpe, "10.0.2.2"),
                target(4, 20, Kind::Ap, "10.0.2.1"),
            ],
        )
        .await?;
        // Site B already has an in-flight target; CPE 1 roams from site A to B.
        set_member_status(&db, id, 3, "in_flight").await?;
        sqlx::query("UPDATE devices SET site_id=20, parent_device_id=4 WHERE id=1")
            .execute(&db)
            .await?;
        let wave = select_wave_candidates(&db, id, 4).await?;
        let picked: Vec<(i64, i64)> = wave.iter().map(|c| (c.site_id, c.device_id)).collect();
        // The roamed CPE is not dispatched at live site B; site A's AP proceeds.
        assert_eq!(picked, vec![(10, 2)]);
        // Claiming with the stale frozen site must also refuse the collision.
        let stale = WaveCandidate {
            device_id: 1,
            site_id: 10,
            sha256: "a".repeat(64),
            starting_version: "1.15.0.54000".into(),
            target_version: "1.15.2.55273".into(),
        };
        assert_eq!(claim_wave(&db, id, 4, &[stale]).await?.len(), 0);
        Ok(())
    }

    #[tokio::test]
    async fn new_parent_waits_for_all_children_after_roam() -> Result<(), Box<dyn std::error::Error>>
    {
        let db = test_db().await?;
        seed_device(&db, 2, "10.0.1.1", 10, "ap", None).await?;
        seed_device(&db, 1, "10.0.1.2", 10, "cpe", Some(2)).await?;
        seed_device(&db, 6, "10.0.2.1", 20, "ap", None).await?;
        seed_device(&db, 3, "10.0.2.2", 20, "cpe", Some(6)).await?;
        seed_device(&db, 4, "10.0.2.3", 20, "cpe", Some(6)).await?;
        seed_device(&db, 5, "10.0.2.4", 20, "cpe", Some(6)).await?;
        let id = create(
            &db,
            "roam-parent",
            9_999_999_999_999,
            2,
            &roam_evidence(),
            &HashSet::new(),
            vec![
                target(1, 10, Kind::Cpe, "10.0.1.2"),
                target(2, 10, Kind::Ap, "10.0.1.1"),
                target(3, 20, Kind::Cpe, "10.0.2.2"),
                target(4, 20, Kind::Cpe, "10.0.2.3"),
                target(5, 20, Kind::Cpe, "10.0.2.4"),
                target(6, 20, Kind::Ap, "10.0.2.1"),
            ],
        )
        .await?;
        // CPE 1 (position 0) roams onto AP 6 (position 5), still pending.
        sqlx::query("UPDATE devices SET site_id=20, parent_device_id=6 WHERE id=1")
            .execute(&db)
            .await?;
        let wave = select_wave_candidates(&db, id, 4).await?;
        let picked: Vec<i64> = wave.iter().map(|c| c.device_id).collect();
        assert_eq!(picked, vec![1, 2]);
        assert_eq!(
            claim_wave(&db, id, 4, &[wave_candidate(6, 20)]).await?,
            Vec::<WaveCandidate>::new()
        );
        assert_eq!(claim_wave(&db, id, 4, &wave).await?.len(), 2);
        for child in [1, 3, 4, 5] {
            assert_eq!(
                claim_wave(&db, id, 4, &[wave_candidate(6, 20)]).await?,
                Vec::<WaveCandidate>::new()
            );
            set_member_status(&db, id, child, "succeeded").await?;
        }
        let next = select_wave_candidates(&db, id, 4).await?;
        assert_eq!(next, vec![wave_candidate(6, 20)]);
        Ok(())
    }

    #[tokio::test]
    async fn same_site_ap_switch_updates_without_breaking_rollout()
    -> Result<(), Box<dyn std::error::Error>> {
        let db = test_db().await?;
        seed_device(&db, 2, "10.0.1.1", 10, "ap", None).await?;
        seed_device(&db, 3, "10.0.1.3", 10, "ap", None).await?;
        seed_device(&db, 1, "10.0.1.2", 10, "cpe", Some(2)).await?;
        let id = create(
            &db,
            "roam-same-site",
            9_999_999_999_999,
            2,
            &roam_evidence(),
            &HashSet::new(),
            vec![
                target(1, 10, Kind::Cpe, "10.0.1.2"),
                target(2, 10, Kind::Ap, "10.0.1.1"),
                target(3, 10, Kind::Ap, "10.0.1.3"),
            ],
        )
        .await?;
        // CPE switches AP 2 -> AP 3 at the same site; AP 3 already succeeded.
        sqlx::query("UPDATE devices SET parent_device_id=3 WHERE id=1")
            .execute(&db)
            .await?;
        set_member_status(&db, id, 3, "succeeded").await?;
        let wave = select_wave_candidates(&db, id, 4).await?;
        let picked: Vec<i64> = wave.iter().map(|c| c.device_id).collect();
        assert_eq!(picked, vec![1]);
        let claimed = claim_wave(&db, id, 4, &wave).await?;
        assert_eq!(claimed.len(), 1);
        assert_eq!(claimed[0].site_id, 10);
        assert_eq!(load(&db, id).await?.status, Status::Running);
        let status: String = sqlx::query_scalar(
            "SELECT status FROM firmware_rollout_devices WHERE rollout_id=? AND device_id=1",
        )
        .bind(id)
        .fetch_one(&db)
        .await?;
        assert_eq!(status, "in_flight");
        Ok(())
    }

    fn wave_candidate(device_id: i64, site_id: i64) -> WaveCandidate {
        WaveCandidate {
            device_id,
            site_id,
            sha256: "a".repeat(64),
            starting_version: "1.15.0.54000".into(),
            target_version: "1.15.2.55273".into(),
        }
    }

    #[tokio::test]
    async fn in_flight_roam_still_records_wave_result() -> Result<(), Box<dyn std::error::Error>> {
        let db = test_db().await?;
        seed_device(&db, 2, "10.0.1.1", 10, "ap", None).await?;
        seed_device(&db, 1, "10.0.1.2", 10, "cpe", Some(2)).await?;
        seed_device(&db, 7, "10.0.1.7", 10, "ap", None).await?;
        seed_device(&db, 4, "10.0.2.1", 20, "ap", None).await?;
        seed_device(&db, 3, "10.0.2.2", 20, "cpe", Some(4)).await?;
        seed_device(&db, 5, "10.0.2.5", 20, "ap", None).await?;
        let id = create(
            &db,
            "inflight-roam",
            9_999_999_999_999,
            2,
            &roam_evidence(),
            &HashSet::new(),
            vec![
                target(1, 10, Kind::Cpe, "10.0.1.2"),
                target(2, 10, Kind::Ap, "10.0.1.1"),
                target(7, 10, Kind::Ap, "10.0.1.7"),
                target(3, 20, Kind::Cpe, "10.0.2.2"),
                target(4, 20, Kind::Ap, "10.0.2.1"),
                target(5, 20, Kind::Ap, "10.0.2.5"),
            ],
        )
        .await?;
        // Original parents already succeeded, so both CPEs may claim first.
        set_member_status(&db, id, 2, "succeeded").await?;
        set_member_status(&db, id, 4, "succeeded").await?;
        let wave = select_wave_candidates(&db, id, 4).await?;
        assert_eq!(claim_wave(&db, id, 4, &wave).await?.len(), 2);
        // 1 roams A->B onto unfinished AP 5; 3 roams B->A onto pending AP 7,
        // a lower-position device at the live site. Neither may wedge.
        sqlx::query("UPDATE devices SET site_id=20, parent_device_id=5 WHERE id=1")
            .execute(&db)
            .await?;
        sqlx::query("UPDATE devices SET site_id=10, parent_device_id=7 WHERE id=3")
            .execute(&db)
            .await?;
        record_wave_result(&db, id, 1, None, false, Some("roamed")).await?;
        record_wave_result(&db, id, 3, None, false, Some("roamed")).await?;
        for device in [1, 3] {
            let status: String = sqlx::query_scalar(
                "SELECT status FROM firmware_rollout_devices WHERE rollout_id=? AND device_id=?",
            )
            .bind(id)
            .bind(device)
            .fetch_one(&db)
            .await?;
            assert_eq!(status, "failed");
        }
        Ok(())
    }

    #[tokio::test]
    async fn cpe_precedes_parent_and_other_site_aps() -> Result<(), Box<dyn std::error::Error>> {
        let db = test_db().await?;
        for device in [2, 3, 4, 5, 6] {
            let ip = format!("10.0.1.{}", device + 10);
            seed_device(&db, device, &ip, 10, "ap", None).await?;
        }
        seed_device(&db, 1, "10.0.1.2", 10, "cpe", Some(6)).await?;
        let id = create(
            &db,
            "deferred-blocks",
            9_999_999_999_999,
            2,
            &roam_evidence(),
            &HashSet::new(),
            vec![
                target(1, 10, Kind::Cpe, "10.0.1.2"),
                target(2, 10, Kind::Ap, "10.0.1.3"),
                target(3, 10, Kind::Ap, "10.0.1.4"),
                target(4, 10, Kind::Ap, "10.0.1.5"),
                target(5, 10, Kind::Ap, "10.0.1.6"),
                target(6, 10, Kind::Ap, "10.0.1.1"),
            ],
        )
        .await?;
        let wave = select_wave_candidates(&db, id, 4).await?;
        let picked: Vec<i64> = wave.iter().map(|c| c.device_id).collect();
        assert_eq!(picked, vec![1]);
        assert_eq!(
            claim_wave(&db, id, 4, &[wave_candidate(6, 10)]).await?,
            Vec::<WaveCandidate>::new()
        );
        assert_eq!(claim_wave(&db, id, 4, &wave).await?.len(), 1);
        Ok(())
    }

    #[tokio::test]
    async fn cpe_with_non_ap_parent_does_not_defer_or_leapfrog()
    -> Result<(), Box<dyn std::error::Error>> {
        let db = test_db().await?;
        // CPE 1 (position 0) points at CPE 3 (position 1) as its live parent.
        // CPE 3 is unfinished in the rollout but is not an AP, so CPE 1 must
        // not defer to it and CPE 3 must not leapfrog ahead of CPE 1.
        // Seed device 3 as an AP with no parent so CPE 1's composite FK
        // (parent_device_id, parent_role='ap') REFERENCES devices(id, role)
        // passes; flip its role to 'cpe' below, as a legacy row would look.
        seed_device(&db, 3, "10.0.1.3", 10, "ap", None).await?;
        seed_device(&db, 1, "10.0.1.2", 10, "cpe", Some(3)).await?;
        let id = create(
            &db,
            "non-ap-parent",
            9_999_999_999_999,
            2,
            &roam_evidence(),
            &HashSet::new(),
            vec![
                target(1, 10, Kind::Cpe, "10.0.1.2"),
                target(3, 10, Kind::Cpe, "10.0.1.3"),
            ],
        )
        .await?;
        {
            let mut conn = db.acquire().await?;
            sqlx::query("PRAGMA foreign_keys = OFF")
                .execute(&mut *conn)
                .await?;
            // A CPE row must have a parent (devices CHECK), so point it at
            // device 1; foreign keys stay off only for this update.
            sqlx::query("UPDATE devices SET role = 'cpe', parent_device_id = 1 WHERE id = 3")
                .execute(&mut *conn)
                .await?;
            sqlx::query("PRAGMA foreign_keys = ON")
                .execute(&mut *conn)
                .await?;
        }
        let wave = select_wave_candidates(&db, id, 4).await?;
        let picked: Vec<i64> = wave.iter().map(|c| c.device_id).collect();
        assert_eq!(picked, vec![1]);
        // The claiming path must also refuse the non-AP parent ahead of the CPE.
        assert_eq!(
            claim_wave(&db, id, 4, &[wave_candidate(3, 10)])
                .await?
                .len(),
            0
        );
        let status: String = sqlx::query_scalar(
            "SELECT status FROM firmware_rollout_devices WHERE rollout_id=? AND device_id=3",
        )
        .bind(id)
        .fetch_one(&db)
        .await?;
        assert_eq!(status, "pending");
        // And the CPE head itself claims cleanly.
        assert_eq!(claim_wave(&db, id, 4, &wave).await?.len(), 1);
        Ok(())
    }

    #[tokio::test]
    async fn duplicate_live_site_in_claim_wave_skips_second_candidate_cleanly()
    -> Result<(), Box<dyn std::error::Error>> {
        let db = test_db().await?;
        seed_device(&db, 1, "10.0.1.1", 10, "ap", None).await?;
        seed_device(&db, 2, "10.0.2.1", 20, "ap", None).await?;
        let id = create(
            &db,
            "dup-live-site",
            9_999_999_999_999,
            2,
            &roam_evidence(),
            &HashSet::new(),
            vec![
                target(1, 10, Kind::Ap, "10.0.1.1"),
                target(2, 20, Kind::Ap, "10.0.2.1"),
            ],
        )
        .await?;
        sqlx::query("UPDATE devices SET site_id=20 WHERE id=1")
            .execute(&db)
            .await?;
        let candidates = vec![wave_candidate(1, 10), wave_candidate(2, 20)];
        let claimed = claim_wave(&db, id, 4, &candidates).await?;
        assert_eq!(claimed.len(), 1);
        assert_eq!(claimed[0].device_id, 1);
        assert_eq!(claimed[0].site_id, 20);
        let status: String = sqlx::query_scalar(
            "SELECT status FROM firmware_rollout_devices WHERE rollout_id=? AND device_id=2",
        )
        .bind(id)
        .fetch_one(&db)
        .await?;
        assert_eq!(status, "pending");
        Ok(())
    }
}
