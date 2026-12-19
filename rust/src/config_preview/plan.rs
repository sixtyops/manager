use std::collections::{BTreeMap, BTreeSet};

use jiff::Timestamp;
use serde::Serialize;
use serde_json::{Map, Value, json};
use sqlx::SqliteConnection;
use tokio::sync::OnceCell;
use zeroize::Zeroizing;

use crate::{
    auth::standards::{
        Assignment,
        capability::{self, ChangeClass, Key, schema::Draft},
        scope::{self, Device, Scope},
    },
    recovery::{SecretStore, StoreError},
};

use super::Error;

const FIRMWARE_FRESHNESS_SECONDS: i64 = 180;

pub(super) struct Plan {
    pub(super) targets: Vec<Target>,
    pub(super) gaps: Vec<Value>,
    pub(super) impact: Impact,
    pub(super) firmware_fresh_until_ms: Option<i64>,
}

#[derive(Serialize)]
pub(super) struct Target {
    pub(super) device_id: i64,
    pub(super) vendor: String,
    pub(super) model: String,
    pub(super) firmware: Option<String>,
    pub(super) apply_method: String,
    pub(super) class: ChangeClass,
    pub(super) held: bool,
    #[serde(skip)]
    pub(super) scopes: [Option<String>; 7],
    #[serde(skip)]
    pub(super) revisions: Vec<(i64, i64)>,
    #[serde(skip)]
    pub(super) patch_digest: [u8; 32],
}

impl Plan {
    pub(super) fn class(&self) -> ChangeClass {
        self.targets
            .iter()
            .map(|target| target.class)
            .max()
            .unwrap_or(ChangeClass::Unknown)
    }
}

#[derive(Default, Serialize)]
pub(super) struct Impact {
    #[serde(skip)]
    pub(super) topology: Vec<(i64, [Option<String>; 7])>,
    ap_ids: BTreeSet<i64>,
    cpe_count: usize,
    offline_cpe_ids: Vec<i64>,
    unknown_cpe_ids: Vec<i64>,
}

#[derive(sqlx::FromRow)]
struct Observation {
    #[sqlx(flatten)]
    device: Device,
    role: String,
    status: String,
    firmware: Option<String>,
    last_seen_at: Option<i64>,
}

impl Impact {
    fn include_cpe(&mut self, cpe: &Observation) {
        self.cpe_count += 1;
        self.topology.push((cpe.device.id, cpe.device.scopes()));
        match cpe.status.as_str() {
            "offline" => self.offline_cpe_ids.push(cpe.device.id),
            "online" => {}
            _ => self.unknown_cpe_ids.push(cpe.device.id),
        }
    }
}

async fn observations(
    conn: &mut SqliteConnection,
    role: &str,
    after: i64,
    now: Timestamp,
) -> sqlx::Result<Vec<Observation>> {
    sqlx::query_as(
        "SELECT d.id, d.vendor, d.model, d.site_id, d.parent_device_id, m.group_id, d.role,
                CASE WHEN s.expires_at > ?1 THEN d.measured_status ELSE 'unknown' END AS status,
                CASE WHEN d.last_seen_at > ?1 - ?2 AND d.last_seen_at <= ?1
                     THEN NULLIF(d.firmware_version, '') END AS firmware,
                d.last_seen_at
         FROM devices d JOIN inventory_device_state s ON s.id = d.id
         LEFT JOIN ap_group_memberships m ON m.ap_id = coalesce(d.parent_device_id, d.id)
         WHERE d.role = ?3 AND d.id > ?4 ORDER BY d.id LIMIT 128",
    )
    .bind(now.as_second())
    .bind(FIRMWARE_FRESHNESS_SECONDS)
    .bind(role)
    .bind(after)
    .fetch_all(conn)
    .await
}

pub(super) async fn read(
    store: &SecretStore,
    conn: &mut SqliteConnection,
    scope: &Scope,
    method: &str,
    fields: &Map<String, Value>,
    now: Timestamp,
) -> Result<Plan, Error> {
    let mut impact = Impact::default();
    let mut targets = Vec::new();
    let mut gaps = Vec::new();
    let mut selected_aps = BTreeSet::new();
    let mut firmware_fresh_until_ms: Option<i64> = None;
    let keys = OnceCell::new();

    for role in ["ap", "cpe"] {
        let mut after = 0;
        loop {
            let rows = observations(conn, role, after, now).await?;
            let Some(last) = rows.last() else { break };
            after = last.device.id;
            for row in &rows {
                let device = &row.device;
                let selected = device.matches(scope);
                if let Some(parent) = device.parent_device_id {
                    if selected || selected_aps.contains(&parent) {
                        impact.include_cpe(row);
                    }
                } else if selected {
                    selected_aps.insert(device.id);
                }
                if !selected {
                    continue;
                }
                if let Some(seen) = row.last_seen_at.filter(|_| row.firmware.is_some()) {
                    let deadline = (seen + FIRMWARE_FRESHNESS_SECONDS) * 1_000;
                    firmware_fresh_until_ms =
                        Some(firmware_fresh_until_ms.map_or(deadline, |prior| prior.min(deadline)));
                }
                impact
                    .ap_ids
                    .insert(device.parent_device_id.unwrap_or(device.id));
                let assignments = scope::assignments(conn, device).await?;
                let (effective, overridden) = overlay(&assignments, scope, fields)?;
                let (target_class, reasons) =
                    assess(store, conn, &keys, row, method, &effective, &overridden).await?;
                let mut revisions: Vec<_> = assignments.iter().map(Assignment::identity).collect();
                revisions.sort_unstable();
                let target = Target {
                    device_id: device.id,
                    vendor: device.vendor.clone(),
                    model: device.model.clone(),
                    firmware: row.firmware.clone(),
                    apply_method: method.into(),
                    class: target_class,
                    held: target_class == ChangeClass::Unknown,
                    scopes: device.scopes(),
                    revisions,
                    // Only requested keys may be written. A narrower override must
                    // never let the original draft value through the permit.
                    patch_digest: super::approval::digest(&requested_patch(fields, &effective)),
                };
                if !reasons.is_empty() {
                    gaps.push(json!({
                        "device_id": device.id, "vendor": device.vendor, "model": device.model,
                        "firmware": target.firmware, "apply_method": method, "reasons": reasons,
                    }));
                }
                targets.push(target);
            }
        }
    }
    Ok(Plan {
        targets,
        gaps,
        impact,
        firmware_fresh_until_ms,
    })
}

pub(super) fn requested_patch(fields: &Map<String, Value>, effective: &Value) -> Value {
    Value::Object(
        fields
            .keys()
            .map(|key| (key.clone(), effective[key].clone()))
            .collect(),
    )
}

pub(super) fn overlay(
    assignments: &[Assignment],
    scope: &Scope,
    fields: &Map<String, Value>,
) -> Result<(Value, Vec<Value>), Error> {
    let mut layers: [Map<String, Value>; 7] = std::array::from_fn(|_| Map::new());
    for assignment in assignments {
        let value = assignment.preview_value()?;
        layers[scope::precedence(&assignment.scope_level)].insert(assignment.field.clone(), value);
    }
    layers[scope::precedence(&scope.level)].extend(fields.clone());
    let mut effective = Map::new();
    let mut overridden = Vec::new();
    for layer in layers {
        for (field, value) in layer {
            if let Some(previous) = effective.insert(field.clone(), value) {
                overridden.push(json!({field: previous}));
            }
        }
    }
    Ok((Value::Object(effective), overridden))
}

async fn assess(
    store: &SecretStore,
    conn: &mut SqliteConnection,
    keys: &OnceCell<Option<(i64, fernet::MultiFernet)>>,
    observation: &Observation,
    method: &str,
    effective: &Value,
    overridden: &[Value],
) -> Result<(ChangeClass, Vec<Value>), Error> {
    let Ok(effective) = Draft::standard(effective) else {
        return Ok((
            ChangeClass::Unknown,
            vec![json!("invalid_saved_assignment")],
        ));
    };
    let Ok(overridden) = overridden
        .iter()
        .map(Draft::standard)
        .collect::<Result<Vec<_>, _>>()
    else {
        return Ok((
            ChangeClass::Unknown,
            vec![json!("invalid_saved_assignment")],
        ));
    };
    let mut passwords = BTreeMap::new();
    let mut unavailable = false;
    let references = std::iter::once(&effective)
        .chain(&overridden)
        .flat_map(Draft::secret_references)
        .collect::<BTreeSet<_>>();
    for (id, version) in references {
        let key = keys
            .get_or_try_init(|| async {
                match store.verified_keyring(conn).await {
                    Ok(key) => Ok(Some(key)),
                    Err(StoreError::Database(error)) => Err(error),
                    Err(_) => Ok(None),
                }
            })
            .await?;
        let Some((generation, keyring)) = key else {
            unavailable = true;
            break;
        };
        let token: Option<String> = sqlx::query_scalar(
            "SELECT ciphertext FROM secret_versions
             WHERE secret_id = ? AND version = ? AND generation = ? AND state = 'verified'",
        )
        .bind(id)
        .bind(version)
        .bind(generation)
        .fetch_optional(&mut *conn)
        .await?;
        if let Some(value) = token.and_then(|token| {
            crate::secrets::decrypt_secret(keyring, id, version, *generation, &token).ok()
        }) {
            passwords.insert((id, version), value);
        } else {
            unavailable = true;
        }
    }
    let (class, mut reasons) = if let Some(firmware) = &observation.firmware {
        let assessment = capability::assess(
            Key {
                vendor: &observation.device.vendor,
                model: &observation.device.model,
                role: &observation.role,
                firmware,
                apply_method: method,
            },
            &effective,
            &overridden,
            |id, version| {
                passwords
                    .get(&(id, version))
                    .map(|value| Zeroizing::new(value.to_vec()))
            },
        );
        (
            assessment.class,
            assessment.gaps.iter().map(|gap| json!(gap)).collect(),
        )
    } else {
        (ChangeClass::Unknown, vec![json!("firmware_unobserved")])
    };
    if unavailable {
        reasons.push(json!("secret_unavailable"));
        return Ok((ChangeClass::Unknown, reasons));
    }
    Ok((class, reasons))
}
