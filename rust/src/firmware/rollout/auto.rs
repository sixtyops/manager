use super::{Evidence, Kind, Rollout, Target, persistence, present, schedule, serial_order};
use crate::firmware::concurrency::Estimate;
use crate::firmware::{Admin, Error, Match, Store, policy, record_approval, sources, targets};
use axum::{
    Extension, Json,
    extract::State,
    http::StatusCode,
    response::{IntoResponse, Response},
};
use jiff::Timestamp;
use serde_json::{Value, json};
use sqlx::SqliteConnection;
use std::{
    collections::{BTreeMap, HashSet},
    net::IpAddr,
};

mod curve;
mod hold;

const AUTO_RAMP_ORDINAL: i64 = 1;

#[derive(sqlx::FromRow)]
struct Device {
    id: i64,
    site_id: i64,
    ip: String,
    parent: Option<String>,
    role: String,
    model: String,
    vendor: String,
    running: String,
    verified: bool,
    last_success: Option<String>,
    snooze_until: Option<i64>,
    snooze_reason: Option<String>,
}

impl Device {
    fn candidate(
        &self,
        family: &targets::Catalog,
        bench: bool,
    ) -> Result<(Target, Match), &'static str> {
        let image = family.target().ok_or(
            family
                .unverified_reason()
                .unwrap_or("No verified target for this family."),
        )?;
        let input = Match {
            sha256: image.sha256.clone(),
            vendor: self.vendor.clone(),
            model: self.model.clone(),
            running_version: policy::canonical_for(&self.vendor, &self.running)
                .ok_or("Check the running version.")?,
            target_version: image.version.clone(),
            allow_downgrade: family.downgrade,
        };
        if !super::super::dispatch::protocol_allowed(
            &self.vendor,
            super::super::protocol::Versions {
                model: &self.model,
                starting: &input.running_version,
                target: &input.target_version,
                digest: &input.sha256,
            },
            bench,
        ) || (self.vendor == "tachyon"
            && crate::devices::registry::find_model(&self.vendor, &self.model)
                .is_none_or(|model| !model.supports_firmware))
        {
            return Err("This model needs firmware bench proof.");
        }
        if !self.verified {
            return Err("Verify the device identity and TLS pin.");
        }
        if !input.allow_downgrade && policy::is_downgrade(&input) {
            return Err("Confirm the downgrade first.");
        }
        if !policy::compatible_with_downgrade(&input, &image.filename, input.allow_downgrade) {
            return Err("Unsupported image or model.");
        }
        let kind = match self.role.as_str() {
            "ap" => Kind::Ap,
            "cpe" => Kind::Cpe,
            "switch" => Kind::Switch,
            _ => return Err("Unsupported role."),
        };
        let target = Target {
            device_id: self.id,
            site_id: self.site_id,
            kind,
            ip: self
                .ip
                .parse::<IpAddr>()
                .map_err(|_| "Check the device address.")?,
            parent_ip: self
                .parent
                .as_deref()
                .map(str::parse)
                .transpose()
                .map_err(|_| "Check the parent address.")?,
            family: family.family.family.into(),
            vendor: self.vendor.clone(),
            model: self.model.clone(),
            sha256: image.sha256.clone(),
            starting_version: input.running_version.clone(),
            version: image.version.clone(),
        };
        Ok((target, input))
    }
}

#[derive(Default, serde::Serialize)]
struct FleetVersions {
    total: usize,
    on_target: usize,
    without_target: usize,
}

#[derive(Default)]
struct Plan {
    fleet: FleetVersions,
    curve: curve::Curve,
    groups: Vec<Value>,
    members: Vec<Target>,
    approvals: BTreeMap<(String, String, String), Match>,
    images: BTreeMap<String, i64>,
    held_families: HashSet<String>,
}

impl Plan {
    fn consider(
        &mut self,
        device: &Device,
        catalog: &targets::Catalog,
        bench: bool,
        now: Timestamp,
    ) -> Option<String> {
        if let Some(until) = device.snooze_until {
            Some(super::snooze_label(until, device.snooze_reason.as_deref()))
        } else if self.held_families.contains(catalog.family.family) {
            Some(hold::BLOCKED_REASON.to_owned())
        } else if catalog.target().is_some()
            && let Some(reason) = super::cadence::reason(
                device.last_success.as_deref(),
                catalog.min_days_between_updates,
                catalog.security_override,
                now,
            )
        {
            Some(reason)
        } else {
            match device.candidate(catalog, bench) {
                Ok((target, input)) => {
                    if let Some(image) = catalog.target() {
                        self.images.insert(image.sha256.clone(), image.size);
                    }
                    self.approvals.insert(
                        (
                            input.sha256.clone(),
                            input.model.clone(),
                            input.running_version.clone(),
                        ),
                        input,
                    );
                    self.members.push(target);
                    None
                }
                Err(reason) => Some(reason.to_owned()),
            }
        }
    }
}

async fn resolve(conn: &mut SqliteConnection, start: i64, bench: bool) -> Result<Plan, Error> {
    let mut catalogs = Vec::new();
    for family in sources::target_families() {
        catalogs.push(targets::catalog(conn, family).await?);
    }
    let now = Timestamp::now();
    let mut held_families = hold::held_families(conn, &catalogs, now.as_millisecond()).await?;
    if bench {
        for catalog in &catalogs {
            if matches!(catalog.family.vendor, "ubiquiti" | "cambium") {
                held_families.remove(catalog.family.family);
            }
        }
    }
    let devices = sqlx::query_as::<_, Device>(
        "SELECT d.id,d.site_id,d.ip,p.ip AS parent,d.role,d.model,lower(d.vendor) AS vendor,
            (SELECT max(last_success_at) FROM firmware_success_times
             WHERE device_id=d.id) AS last_success,
            coalesce(d.firmware_version,'') AS running,
            coalesce(length(trim(d.verified_serial))>0 AND length(d.pinned_fingerprint)=32,0) AS verified,
            z.snooze_until, z.snooze_reason
         FROM devices d LEFT JOIN devices p ON p.id=d.parent_device_id
         LEFT JOIN active_firmware_snoozes z ON z.device_id=d.id ORDER BY d.id",
    )
    .fetch_all(&mut *conn)
    .await?;
    let mut plan = Plan {
        held_families,
        ..Plan::default()
    };
    let mut groups = BTreeMap::new();
    plan.fleet.total = devices.len();
    for device in &devices {
        let Some(catalog) = catalogs
            .iter()
            .find(|c| c.family.vendor == device.vendor && c.family.matches_model(&device.model))
        else {
            plan.fleet.without_target += 1;
            continue;
        };
        let version = catalog.target().map(|i| i.version.as_str());
        if version.is_none() {
            plan.fleet.without_target += 1;
        } else if policy::canonical_for(&device.vendor, &device.running).as_deref() == version {
            plan.fleet.on_target += 1;
            continue;
        }
        let reason = plan.consider(device, catalog, bench, now);
        let rank = match device.role.as_str() {
            "cpe" => 0,
            "ap" => 1,
            _ => 2,
        };
        let key = (
            rank,
            &device.role,
            &device.vendor,
            catalog.family.family,
            &device.model,
            &device.running,
            version,
            reason,
        );
        let group = groups.entry(key).or_insert_with(Vec::new);
        group.push(device.id);
    }
    serial_order(&mut plan.members);
    let selected = curve::select(conn, &mut plan, start).await?;
    for ((_, kind, vendor, family, model, running_version, target_version, blocked_reason), ids) in
        groups
    {
        let canary = plan
            .members
            .first()
            .is_some_and(|t| ids.contains(&t.device_id));
        plan.groups.push(json!({"kind":kind,"vendor":vendor,"family":family,"model":model,"running_version":running_version,
        "target_version":target_version,"blocked_reason":blocked_reason,"device_count":ids.len(),"planned_count":ids.iter().filter(|id| selected.contains(id)).count(),"canary":canary}));
    }
    plan.groups.sort_by_key(|g| g["canary"] != true);
    Ok(plan)
}

/// Resolve the window and plan together. The least-tested selected artifact sets the minute ramp.
async fn plan_window(
    conn: &mut SqliteConnection,
    bench: bool,
) -> Result<
    (
        Result<schedule::ScheduledWindow, schedule::ScheduleError>,
        Plan,
    ),
    Error,
> {
    let mut window = curve::window(conn).await;
    for skipped in [false, true] {
        let start = window.as_ref().map_or(i64::MIN, |w| w.start_utc_ms);
        let plan = resolve(conn, start, bench).await?;
        let Ok(current) = &mut window else {
            return Ok((window, plan));
        };
        curve::ramp(conn, &plan, current).await?;
        if skipped || current.cutoff_utc_ms > Timestamp::now().as_millisecond() {
            return Ok((window, plan));
        }
        // The first-window ramp already closed this window. Plan the next one.
        window = schedule::resolve_next(&mut *conn, current.window_end_utc_ms, None).await;
    }
    Err(Error::Conflict("The maintenance window expired."))
}

async fn existing(
    conn: &mut SqliteConnection,
    window: &schedule::ScheduledWindow,
    plan: &Plan,
) -> Result<Option<Rollout>, Error> {
    let row = sqlx::query(
        "SELECT * FROM firmware_rollouts
         WHERE window_key=? AND status IN ('queued','running','held')",
    )
    .bind(&window.window_key)
    .fetch_optional(conn)
    .await?;
    let Some(row) = row else { return Ok(None) };
    let rollout = super::rollout_from(&row).map_err(|_| Error::Incompatible)?;
    if !rollout.scheduled
        || rollout.ramp_ordinal != AUTO_RAMP_ORDINAL
        || rollout.plan_digest
            != persistence::digest(
                rollout.id,
                &window.window_key,
                Some(window.start_utc_ms),
                window.cutoff_utc_ms,
                true,
                &plan.members,
            )
    {
        return Err(Error::Conflict(
            "Inspect the existing rollout. Its plan differs from the current targets.",
        ));
    }
    Ok(Some(rollout))
}

const FAILURE_REASON: &str = "A prior scheduled firmware failure needs resolution.";

async fn has_unresolved_failure(
    conn: &mut SqliteConnection,
    window_key: &str,
) -> Result<bool, Error> {
    Ok(sqlx::query_scalar::<_, bool>(
        "SELECT EXISTS(
            SELECT 1 FROM firmware_rollouts r
            WHERE r.scheduled=1
              AND r.status IN ('held','cancelled')
              AND (r.status='held' OR r.window_key=?)
              AND (r.held_reason!='cutoff' OR EXISTS (
                  SELECT 1 FROM firmware_rollout_devices d
                  WHERE d.rollout_id=r.id AND d.status='failed'
              ))
        )",
    )
    .bind(window_key)
    .fetch_one(&mut *conn)
    .await?)
}

pub(super) async fn require_clear_failure(
    conn: &mut SqliteConnection,
    window_key: &str,
) -> Result<(), (StatusCode, Json<Value>)> {
    if has_unresolved_failure(conn, window_key)
        .await
        .map_err(|_| {
            present::api_error(
                StatusCode::INTERNAL_SERVER_ERROR,
                "Firmware failure lookup failed.",
            )
        })?
    {
        return Err(present::api_error(StatusCode::CONFLICT, FAILURE_REASON));
    }
    Ok(())
}

pub(crate) async fn preview(
    State(store): State<Store>,
    Extension(_): Extension<Admin>,
) -> Result<Json<Value>, Error> {
    store.weather.refresh(&store.database).await?;
    let mut tx = store.database.begin().await?;
    let (window, mut plan) = plan_window(&mut tx, store.dev_firmware_bench).await?;
    let requested = plan.curve.requested_concurrency(&mut tx).await?;
    let window = match window {
        Ok(w) => w,
        Err(schedule::ScheduleError::Disabled) => {
            return Ok(Json(
                json!({"window":{"enabled":false},"fleet":plan.fleet,"groups":plan.groups,"rollout":null,"curve":plan.curve,
                "concurrency":Estimate::unavailable(requested, "disabled")}),
            ));
        }
        Err(e) => return Err(Error::Conflict(e.message())),
    };
    let selection = persistence::digest(
        0,
        &window.window_key,
        Some(window.start_utc_ms),
        window.cutoff_utc_ms,
        true,
        &plan.members,
    );
    let (current, drift_reason) = match existing(&mut tx, &window, &plan).await {
        Ok(current) => (current, None),
        Err(Error::Conflict(reason)) => (None, Some(reason)),
        Err(error) => return Err(error),
    };
    let blocked_by_failure = has_unresolved_failure(&mut tx, &window.window_key).await?;
    let weather_hold = store.weather.cached(&mut tx).await?.hold_reason();
    if weather_hold.is_some() {
        plan.curve.block_window();
    }
    let blocked_reason = drift_reason
        .or(blocked_by_failure.then_some(FAILURE_REASON))
        .or(weather_hold);
    if let Some(reason) = blocked_reason {
        for group in &mut plan.groups {
            if group["blocked_reason"].is_null() {
                group["blocked_reason"] = json!(reason);
            }
            group["canary"] = json!(false);
            group["planned_count"] = json!(0);
        }
    }
    let concurrency = if blocked_reason.is_some() {
        Estimate::unavailable(requested, "blocked")
    } else {
        let sites: HashSet<_> = plan.members.iter().map(|target| target.site_id).collect();
        // The v2 plan digest has no approved concurrency limit.
        Estimate::for_plan(
            requested,
            AUTO_RAMP_ORDINAL,
            None,
            plan.members.len(),
            sites.len(),
        )
    };
    tx.commit().await?;
    let rollout = if blocked_by_failure || weather_hold.is_some() {
        Value::Null
    } else if let Some(r) = current {
        let armed = present::grant_is_active(&store.database, &r)
            .await
            .map_err(|_| Error::Conflict("Check the arming state."))?;
        json!({"id":r.id,"status":r.status.as_str(),"window_key":r.window_key,"plan_digest":r.plan_digest,"armed":armed})
    } else {
        Value::Null
    };
    Ok(Json(
        json!({"window":{"enabled":true,"window_key":window.window_key,"start_utc_ms":window.start_utc_ms,
        "window_end_utc_ms":window.window_end_utc_ms,"cutoff_utc_ms":window.cutoff_utc_ms,"timezone":window.timezone},
        "blocked_reason":weather_hold,"selection":selection,"now_ms":Timestamp::now().as_millisecond(),"curve":plan.curve,"rollout":rollout,"fleet":plan.fleet,"groups":plan.groups,
        "concurrency":concurrency}),
    ))
}

pub(crate) async fn create(
    State(store): State<Store>,
    Extension(admin): Extension<Admin>,
    Json(_): Json<sources::Empty>,
) -> Result<Response, Error> {
    let _permit = store.io_permit.try_acquire().map_err(|_| Error::Busy)?;
    let mut read = store.database.begin().await?;
    let (initial_window, initial) = plan_window(&mut read, store.dev_firmware_bench).await?;
    let initial_window = initial_window.map_err(|e| Error::Conflict(e.message()))?;
    let images = initial.images;
    read.commit().await?;
    for (sha, size) in &images {
        if !super::super::check_blob(&store, sha, *size).await? {
            return Err(Error::Conflict("Check the downloaded image."));
        }
    }
    store.weather.refresh(&store.database).await?;
    let mut tx = store.database.begin_with("BEGIN IMMEDIATE").await?;
    if sqlx::query_scalar::<_, bool>(
        "SELECT stopped_at IS NOT NULL FROM config_stop WHERE singleton=1",
    )
    .fetch_one(&mut *tx)
    .await?
    {
        return Err(Error::Conflict("Global Stop is active."));
    }
    if let Some(reason) = store.weather.cached(&mut tx).await?.hold_reason() {
        return Err(Error::Conflict(reason));
    }
    let (window, plan) = plan_window(&mut tx, store.dev_firmware_bench).await?;
    let window = window.map_err(|e| Error::Conflict(e.message()))?;
    if initial_window != window {
        return Err(Error::Conflict("The window changed. Refresh the plan."));
    }
    if plan.members.is_empty() {
        return Err(Error::Conflict("No eligible radios."));
    }
    if plan.images != images {
        return Err(Error::Conflict("The target changed. Refresh the plan."));
    }
    let existing_rollout = existing(&mut tx, &window, &plan).await?;
    if existing_rollout.is_none() && has_unresolved_failure(&mut tx, &window.window_key).await? {
        return Err(Error::Conflict(FAILURE_REASON));
    }
    let (id, status) = if let Some(r) = existing_rollout {
        (r.id, StatusCode::OK)
    } else {
        let mut evidence = Vec::new();
        for input in plan.approvals.values() {
            record_approval(
                &mut tx,
                &admin,
                input,
                &input.running_version,
                &input.target_version,
            )
            .await?;
            evidence.push(Evidence {
                vendor: input.vendor.clone(),
                model: input.model.clone(),
                sha256: input.sha256.clone(),
                target_version: input.target_version.clone(),
            });
        }
        let id = persistence::insert(
            &mut tx,
            &window.window_key,
            window.cutoff_utc_ms,
            AUTO_RAMP_ORDINAL,
            true,
            Some(window.start_utc_ms),
            &evidence,
            &plan.held_families,
            plan.members,
            store.dev_firmware_bench,
        )
        .await
        .map_err(|_| Error::Conflict("Cannot queue this rollout."))?;
        admin
            .record(&mut tx, "firmware.rollout.created", id)
            .await?;
        (id, StatusCode::CREATED)
    };
    if Timestamp::now().as_millisecond() >= window.cutoff_utc_ms {
        return Err(Error::Conflict("The maintenance window expired."));
    }
    tx.commit().await?;
    let rollout = super::load(&store.database, id)
        .await
        .map_err(|_| Error::Missing)?;
    Ok(match present::view(&store.database, &rollout).await {
        Ok(view) => (status, Json(view)).into_response(),
        Err(error) => error.into_response(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    async fn bench_pool() -> sqlx::SqlitePool {
        let pool = sqlx::SqlitePool::connect("sqlite::memory:").await.unwrap();
        crate::bootstrap::storage::MIGRATIONS
            .run(&pool)
            .await
            .unwrap();
        let mut conn = pool.acquire().await.unwrap();
        sqlx::raw_sql(
            "INSERT INTO sites(id,name) VALUES(1,'lab');
             INSERT INTO firmware_artifacts(sha256,filename,size) VALUES
                (printf('%064x',1),'ePMP-AC-v4.8.0.img',3),(printf('%064x',2),'75ba-wave-4.1.2.bin',4);
             INSERT INTO firmware_approvals(sha256,vendor,model,running_version,target_version)
                VALUES(printf('%064x',1),'cambium','ePMP AC','4.7.1','4.8.0');
             INSERT INTO firmware_releases(vendor,family,version,channel,checksum,sha256)
                VALUES('ubiquiti','wave','4.1.2','stable',printf('%064x',2),printf('%064x',2));
             INSERT INTO firmware_family_targets(vendor,family,pin) VALUES('cambium','epmp-ac',printf('%064x',1));
             INSERT INTO secret_versions VALUES ('secret1',1,'verified',1,'fixture'),('secret2',1,'verified',1,'fixture');
             INSERT INTO devices(id,site_id,ip,vendor,model,role,verified_serial,pinned_fingerprint,firmware_version,secret_id,secret_version) VALUES
                (1,1,'127.0.0.1','cambium','ePMP AC','ap','serial1',zeroblob(32),'4.7.1','secret1',1),
                (2,1,'::1','ubiquiti','Wave-AP-Micro','ap','serial2',zeroblob(32),'4.1.0','secret2',1);",
        )
        .execute(&mut *conn).await.unwrap();
        drop(conn);
        pool
    }

    #[tokio::test]
    async fn snooze_skips_device_parent_and_site_until_expiry() {
        let pool = bench_pool().await;
        let mut conn = pool.acquire().await.unwrap();
        sqlx::raw_sql("UPDATE devices SET role='cpe', parent_device_id=1 WHERE id=2;
            UPDATE devices SET firmware_snooze_until=unixepoch()+604800, firmware_snooze_reason='Tower climb' WHERE id=2;")
            .execute(&mut *conn).await.unwrap();
        let plan = resolve(&mut conn, 0, true).await.unwrap();
        assert_eq!(plan.members.len(), 1);
        assert_eq!(plan.members[0].device_id, 1);
        assert!(plan.groups.iter().any(|group| {
            group["blocked_reason"]
                .as_str()
                .is_some_and(|s| s.starts_with("Snoozed until ") && s.ends_with("Tower climb"))
        }));
        sqlx::raw_sql(
            "UPDATE firmware_family_targets SET min_days_between_updates=30, security_override=1;
            UPDATE devices SET firmware_snooze_until=unixepoch() WHERE id=2;
            UPDATE devices SET firmware_snooze_until=unixepoch()+604800 WHERE id=1;",
        )
        .execute(&mut *conn)
        .await
        .unwrap();
        assert_eq!(
            resolve(&mut conn, 0, true).await.unwrap().members,
            Vec::<Target>::new()
        );
        sqlx::raw_sql(
            "UPDATE devices SET firmware_snooze_until=NULL;
            UPDATE sites SET firmware_snooze_until=unixepoch()+604800;",
        )
        .execute(&mut *conn)
        .await
        .unwrap();
        assert_eq!(
            resolve(&mut conn, 0, true).await.unwrap().members,
            Vec::<Target>::new()
        );
        sqlx::query("UPDATE sites SET firmware_snooze_until=unixepoch()")
            .execute(&mut *conn)
            .await
            .unwrap();
        assert_eq!(resolve(&mut conn, 0, true).await.unwrap().members.len(), 2);
    }

    #[tokio::test]
    async fn dev_bench_plans_use_pinned_cambium_upload_and_wave_release() {
        let pool = bench_pool().await;
        let mut conn = pool.acquire().await.unwrap();
        assert_eq!(
            resolve(&mut conn, 0, false).await.unwrap().members,
            Vec::<Target>::new()
        );
        let plan = resolve(&mut conn, 0, true).await.unwrap();
        assert_eq!(
            plan.members
                .iter()
                .map(|member| member.vendor.as_str())
                .collect::<Vec<_>>(),
            ["cambium", "ubiquiti"]
        );
    }
}
