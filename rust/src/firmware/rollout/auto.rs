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

#[derive(Default)]
struct Plan {
    groups: Vec<Value>,
    members: Vec<Target>,
    approvals: BTreeMap<(String, String, String), Match>,
    images: BTreeMap<String, i64>,
}

async fn resolve(conn: &mut SqliteConnection) -> Result<Plan, Error> {
    let mut catalogs = Vec::new();
    for family in sources::families() {
        catalogs.push(targets::catalog(conn, family).await?);
    }
    let devices = sqlx::query_as::<_, Device>(
        "SELECT d.id,d.site_id,d.ip,p.ip AS parent,d.role,d.model,lower(d.vendor) AS vendor,
            coalesce(d.firmware_version,'') AS running,
            coalesce(length(trim(d.verified_serial))>0 AND length(d.pinned_fingerprint)=32,0) AS verified
         FROM devices d LEFT JOIN devices p ON p.id=d.parent_device_id ORDER BY d.id",
    )
    .fetch_all(conn)
    .await?;
    let mut plan = Plan::default();
    let mut groups = BTreeMap::new();
    for device in &devices {
        let Some(catalog) = catalogs.iter().find(|c| {
            c.family.vendor == device.vendor && c.family.models.contains(&device.model.as_str())
        }) else {
            continue;
        };
        let version = catalog.target().map(|i| i.version.as_str());
        if version.is_some() && policy::canonical_version(&device.running).as_deref() == version {
            continue;
        }
        let reason = match device.candidate(catalog) {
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
    for ((_, kind, vendor, family, model, running_version, target_version, blocked_reason), ids) in
        groups
    {
        let canary = plan
            .members
            .first()
            .is_some_and(|t| ids.contains(&t.device_id));
        plan.groups.push(json!({"kind":kind,"vendor":vendor,"family":family,"model":model,"running_version":running_version,
        "target_version":target_version,"blocked_reason":blocked_reason,"device_count":ids.len(),"canary":canary}));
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

pub(crate) async fn preview(
    State(store): State<Store>,
    Extension(_): Extension<Admin>,
) -> Result<Json<Value>, Error> {
    let mut tx = store.database.begin().await?;
    let plan = resolve(&mut tx).await?;
    let window =
        match schedule::resolve_next(&mut *tx, Timestamp::now().as_millisecond(), Some(1)).await {
            Ok(w) => w,
            Err(schedule::ScheduleError::Disabled) => {
                return Ok(Json(
                    json!({"window":{"enabled":false},"groups":plan.groups,"rollout":null}),
                ));
            }
            Err(e) => return Err(Error::Conflict(e.message())),
        };
    let current = existing(&mut tx, &window, &plan).await?;
    tx.commit().await?;
    let rollout = if let Some(r) = current {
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
        "rollout":rollout,"groups":plan.groups}),
    ))
}

pub(crate) async fn create(
    State(store): State<Store>,
    Extension(admin): Extension<Admin>,
    Json(_): Json<sources::Empty>,
) -> Result<Response, Error> {
    let _permit = store.io_permit.try_acquire().map_err(|_| Error::Busy)?;
    let mut read = store.database.begin().await?;
    let images = resolve(&mut read).await?.images;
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
    let window = schedule::resolve_next(&mut *tx, Timestamp::now().as_millisecond(), Some(1))
        .await
        .map_err(|e| Error::Conflict(e.message()))?;
    let plan = resolve(&mut tx).await?;
    if plan.members.is_empty() {
        return Err(Error::Conflict("No eligible radios."));
    }
    if plan.images != images {
        return Err(Error::Conflict("The target changed. Refresh the plan."));
    }
    let (id, status) = if let Some(r) = existing(&mut tx, &window, &plan).await? {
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
            &HashSet::new(),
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
