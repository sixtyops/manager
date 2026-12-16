use super::{Evidence, Kind, Rollout, Target, persistence, present, schedule, serial_order};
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
}

impl Device {
    fn candidate(&self, family: &targets::Catalog) -> Result<(Target, Match), &'static str> {
        let image = family
            .target()
            .ok_or("No verified target for this family.")?;
        let input = Match {
            sha256: image.sha256.clone(),
            vendor: self.vendor.clone(),
            model: self.model.clone(),
            running_version: policy::canonical_version(&self.running)
                .ok_or("Check the running version.")?,
            target_version: image.version.clone(),
            allow_downgrade: family.downgrade,
        };
        if crate::devices::registry::find_model(&self.vendor, &self.model)
            .is_none_or(|model| !model.supports_firmware)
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

async fn resolve(conn: &mut SqliteConnection, start: i64) -> Result<Plan, Error> {
    let mut catalogs = Vec::new();
    for family in sources::families() {
        catalogs.push(targets::catalog(conn, family).await?);
    }
    let held_families =
        hold::held_families(conn, &catalogs, Timestamp::now().as_millisecond()).await?;
    let devices = sqlx::query_as::<_, Device>(
        "SELECT d.id,d.site_id,d.ip,p.ip AS parent,d.role,d.model,lower(d.vendor) AS vendor,
            coalesce(d.firmware_version,'') AS running,
            coalesce(length(trim(d.verified_serial))>0 AND length(d.pinned_fingerprint)=32,0) AS verified
         FROM devices d LEFT JOIN devices p ON p.id=d.parent_device_id ORDER BY d.id",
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
        let Some(catalog) = catalogs.iter().find(|c| {
            c.family.vendor == device.vendor && c.family.models.contains(&device.model.as_str())
        }) else {
            plan.fleet.without_target += 1;
            continue;
        };
        let version = catalog.target().map(|i| i.version.as_str());
        if version.is_none() {
            plan.fleet.without_target += 1;
        } else if policy::canonical_version(&device.running).as_deref() == version {
            plan.fleet.on_target += 1;
            continue;
        }
        let reason = if plan.held_families.contains(catalog.family.family) {
            Some(hold::BLOCKED_REASON)
        } else {
            match device.candidate(catalog) {
                Ok((target, input)) => {
                    if let Some(image) = catalog.target() {
                        plan.images.insert(image.sha256.clone(), image.size);
                    }
                    plan.approvals.insert(
                        (
                            input.sha256.clone(),
                            input.model.clone(),
                            input.running_version.clone(),
                        ),
                        input,
                    );
                    plan.members.push(target);
                    None
                }
                Err(reason) => Some(reason),
            }
        };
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
        || rollout.ramp_ordinal != 1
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
              AND ((r.status='held' OR r.window_key=?)
                   AND r.held_reason IS NOT NULL AND r.held_reason!='cutoff'
                OR EXISTS (SELECT 1 FROM firmware_rollout_devices d
                           WHERE d.rollout_id=r.id AND d.status='failed'
                             AND (r.status='held' OR r.window_key=?
                               OR NOT EXISTS (SELECT 1 FROM firmware_attempts a
                                              WHERE a.device_id=d.device_id
                                                AND a.artifact_sha256=d.artifact_sha256
                                                AND a.model=d.model
                                                AND a.target_version=d.target_version
                                                AND a.state='succeeded' AND a.outcome='verified'
                                                AND a.updated_at>coalesce((SELECT f.updated_at
                                                                           FROM firmware_attempts f
                                                                           WHERE f.id=d.attempt_id),r.updated_at)
                                                AND a.id=(SELECT max(latest.id)
                                                          FROM firmware_attempts latest
                                                          WHERE latest.device_id=d.device_id))))
              )
        )",
    )
    .bind(window_key)
    .bind(window_key)
    .fetch_one(&mut *conn)
    .await?)
}

pub(crate) async fn preview(
    State(store): State<Store>,
    Extension(_): Extension<Admin>,
) -> Result<Json<Value>, Error> {
    let mut tx = store.database.begin().await?;
    let window = curve::window(&mut tx).await;
    let mut plan = resolve(
        &mut tx,
        window.as_ref().map_or(i64::MIN, |w| w.start_utc_ms),
    )
    .await?;
    let window = match window {
        Ok(w) => w,
        Err(schedule::ScheduleError::Disabled) => {
            return Ok(Json(
                json!({"window":{"enabled":false},"fleet":plan.fleet,"groups":plan.groups,"rollout":null,"curve":plan.curve}),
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
    if let Some(reason) = drift_reason.or(blocked_by_failure.then_some(FAILURE_REASON)) {
        for group in &mut plan.groups {
            if group["blocked_reason"].is_null() {
                group["blocked_reason"] = json!(reason);
            }
            group["canary"] = json!(false);
            group["planned_count"] = json!(0);
        }
    }
    tx.commit().await?;
    let rollout = if blocked_by_failure {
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
        "selection":selection,"now_ms":Timestamp::now().as_millisecond(),"curve":plan.curve,"rollout":rollout,"fleet":plan.fleet,"groups":plan.groups}),
    ))
}

pub(crate) async fn create(
    State(store): State<Store>,
    Extension(admin): Extension<Admin>,
    Json(_): Json<sources::Empty>,
) -> Result<Response, Error> {
    let _permit = store.io_permit.try_acquire().map_err(|_| Error::Busy)?;
    let mut read = store.database.begin().await?;
    let initial_window = curve::window(&mut read)
        .await
        .map_err(|e| Error::Conflict(e.message()))?;
    let images = resolve(&mut read, initial_window.start_utc_ms)
        .await?
        .images;
    read.commit().await?;
    for (sha, size) in &images {
        if !super::super::check_blob(&store, sha, *size).await? {
            return Err(Error::Conflict("Check the downloaded image."));
        }
    }
    let mut tx = store.database.begin_with("BEGIN IMMEDIATE").await?;
    if sqlx::query_scalar::<_, bool>(
        "SELECT stopped_at IS NOT NULL FROM config_stop WHERE singleton=1",
    )
    .fetch_one(&mut *tx)
    .await?
    {
        return Err(Error::Conflict("Global Stop is active."));
    }
    let window = curve::window(&mut tx)
        .await
        .map_err(|e| Error::Conflict(e.message()))?;
    if initial_window != window {
        return Err(Error::Conflict("The window changed. Refresh the plan."));
    }
    let plan = resolve(&mut tx, window.start_utc_ms).await?;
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
            1,
            true,
            Some(window.start_utc_ms),
            &evidence,
            &plan.held_families,
            plan.members,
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
