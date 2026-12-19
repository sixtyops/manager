use std::collections::BTreeMap;

use axum::{
    Json, Router,
    extract::State,
    http::{StatusCode, Uri},
    response::{IntoResponse, Response as HttpResponse},
    routing::get,
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sqlx::FromRow;

use crate::{recovery::SecretStore, snapshots::SnapshotError};

use super::{Action, MAX_EVIDENCE_AGE_MS, Managed, Observed, ObservedSource, Status, classify};
use crate::auth::Vendor;
#[cfg_attr(
    not(test),
    expect(
        clippy::enum_glob_use,
        reason = "Connector lint counts explicit vendor variants as driver paths"
    )
)]
use crate::auth::Vendor::*;
use crate::auth::standards::capability::ChangeClass;

#[derive(FromRow)]
struct Device {
    id: i64,
    ip: String,
    vendor: String,
    model: String,
    site_id: i64,
    parent_device_id: Option<i64>,
    group_id: Option<i64>,
}

#[derive(FromRow)]
struct Assignment {
    id: i64,
    scope_level: String,
    scope_id: String,
    field: String,
    value_json: Option<String>,
    secret_id: Option<String>,
    secret_version: Option<i64>,
    revision: i64,
}

#[derive(Serialize)]
struct Item {
    device_id: i64,
    ip: String,
    vendor: String,
    model: String,
    field: String,
    expected: Value,
    observed: Option<Value>,
    status: Status,
    source: String,
    source_level: String,
    source_id: String,
    revision: i64,
    assignment_id: i64,
    captured_at: Option<i64>,
}

#[derive(Serialize)]
struct Summary {
    compliant: usize,
    drift: usize,
    unknown: usize,
    total: usize,
}

#[derive(Serialize)]
pub(crate) struct Response {
    summary: Summary,
    items: Vec<Item>,
    next_offset: Option<usize>,
    total: usize,
}

#[derive(Clone, Deserialize)]
struct Filters {
    offset: Option<usize>,
    limit: Option<usize>,
    device_id: Option<i64>,
    vendor: Option<String>,
    status: Option<String>,
    max_age_seconds: Option<i64>,
}

#[derive(Debug, thiserror::Error)]
pub(crate) enum Error {
    #[error("The standards database is unavailable.")]
    Database(#[from] sqlx::Error),
    #[error("The configuration snapshot store is unavailable.")]
    Snapshot(#[from] SnapshotError),
}

impl SecretStore {
    async fn evaluate_fleet_drift(
        &self,
        filters: &Filters,
        now_ms: i64,
    ) -> Result<Response, Error> {
        let _slot = self.slot_readers.read().await;
        let mut tx = self.database.begin().await?;
        let mut device_query = sqlx::QueryBuilder::new(
            "SELECT d.id, d.ip, d.vendor, d.model, d.site_id, d.parent_device_id, m.group_id FROM devices d LEFT JOIN ap_group_memberships m ON m.ap_id = coalesce(d.parent_device_id, d.id) WHERE d.role IN ('ap', 'cpe')",
        );
        if let Some(id) = filters.device_id {
            device_query.push(" AND d.id = ").push_bind(id);
        }
        if let Some(vendor) = filters.vendor.as_deref() {
            device_query
                .push(" AND d.vendor = ")
                .push_bind(vendor)
                .push(" COLLATE NOCASE");
        }
        let devices: Vec<Device> = device_query.build_query_as().fetch_all(&mut *tx).await?;
        let assignments: Vec<Assignment> = sqlx::query_as(
            "SELECT id, scope_level, scope_id, field, value_json, secret_id, secret_version, revision FROM standard_assignments",
        )
        .fetch_all(&mut *tx)
        .await?;
        if assignments.is_empty() {
            tx.commit().await?;
            return Ok(response(Vec::new(), filters));
        }

        let mut resolved = Vec::new();
        let mut snapshot_ids = Vec::new();
        for device in &devices {
            let assignments_for_device = effective_assignments(device, &assignments);
            if !assignments_for_device.is_empty() {
                snapshot_ids.push(device.id);
                resolved.extend(
                    assignments_for_device
                        .into_iter()
                        .map(|assignment| (device, assignment)),
                );
            }
        }
        let snapshots = self.latest_configs_in_tx(&mut tx, &snapshot_ids).await?;
        tx.commit().await?;
        let max_age_seconds = MAX_EVIDENCE_AGE_MS / 1_000;
        let max_age = filters
            .max_age_seconds
            .unwrap_or(max_age_seconds)
            .clamp(1, max_age_seconds)
            * 1_000;
        let mut items = Vec::with_capacity(resolved.len());
        for (device, assignment) in resolved {
            items.push(assess(
                device,
                assignment,
                snapshots.get(&device.id),
                now_ms,
                max_age,
            ));
        }
        items.sort_by(|a, b| (a.device_id, &a.field).cmp(&(b.device_id, &b.field)));
        Ok(response(items, filters))
    }
}

fn assess(
    device: &Device,
    assignment: &Assignment,
    snapshot: Option<&(i64, Value)>,
    now_ms: i64,
    max_age: i64,
) -> Item {
    let expected = assignment.value();
    let public_expected = if assignment.field == "snmp" && expected.get("secret").is_none() {
        json!("[redacted]")
    } else {
        expected.clone()
    };
    let captured_at = snapshot.map(|(at, _)| *at);
    let reading =
        snapshot.and_then(|(_, config)| extract(&device.vendor, &assignment.field, config));
    let effective_max_age = max_age.clamp(1, MAX_EVIDENCE_AGE_MS);
    let (status, source, observed) = match (snapshot, reading) {
        (Some((at, _)), _) if *at > now_ms || now_ms.saturating_sub(*at) > effective_max_age => {
            (Status::Unknown, "stale".to_owned(), None)
        }
        (None, _) | (_, None) => (Status::Unknown, "missing".to_owned(), None),
        (_, Some(value)) if assignment.field == "snmp" && value.as_str() == Some("[redacted]") => {
            (Status::Unknown, "device_readback".to_owned(), None)
        }
        (_, Some(_)) if expected.get("secret").is_some() => {
            (Status::Unknown, "device_readback".to_owned(), None)
        }
        (Some((at, _)), Some(value)) => {
            let managed = Managed {
                device_id: device.id,
                field: assignment.field.clone(),
                expected: expected.clone(),
                revision: assignment.revision,
                assignment_id: assignment.id,
                source_level: assignment.scope_level.clone(),
                source_id: assignment.scope_id.clone(),
            };
            let observed = Observed {
                value: Some(value.clone()),
                source: ObservedSource::DeviceReadback,
                at_ms: *at,
            };
            let assessment = classify(&managed, Some(&observed), ChangeClass::Unknown, now_ms);
            debug_assert_ne!(assessment.action, Action::QueueSafe);
            let shown = if assessment.status == Status::Unknown {
                None
            } else {
                Some(value)
            };
            (assessment.status, assessment.source, shown)
        }
    };
    Item {
        device_id: device.id,
        ip: device.ip.clone(),
        vendor: device.vendor.clone(),
        model: device.model.clone(),
        field: assignment.field.clone(),
        expected: public_expected,
        observed: if assignment.field == "snmp" {
            None
        } else {
            observed
        },
        status,
        source,
        source_level: assignment.scope_level.clone(),
        source_id: assignment.scope_id.clone(),
        revision: assignment.revision,
        assignment_id: assignment.id,
        captured_at,
    }
}

impl Assignment {
    fn value(&self) -> Value {
        self.value_json
            .as_deref()
            .and_then(|s| serde_json::from_str(s).ok())
            .unwrap_or_else(
                || json!({"secret":{"id":self.secret_id,"version":self.secret_version}}),
            )
    }
}

fn effective_assignments<'a>(device: &Device, all: &'a [Assignment]) -> Vec<&'a Assignment> {
    let scopes = [
        ("global", "all".to_string()),
        ("vendor", device.vendor.clone()),
        (
            "model",
            format!(
                "{}:{}",
                device.vendor.replace('%', "%25").replace(':', "%3A"),
                device.model
            ),
        ),
        ("site", device.site_id.to_string()),
        (
            "ap_group",
            device.group_id.map_or(String::new(), |id| id.to_string()),
        ),
        (
            "ap",
            device.parent_device_id.unwrap_or(device.id).to_string(),
        ),
        (
            "cpe",
            if device.parent_device_id.is_some() {
                device.id.to_string()
            } else {
                String::new()
            },
        ),
    ];
    let mut best: BTreeMap<&str, (&Assignment, usize)> = BTreeMap::new();
    for assignment in all {
        if let Some((index, _)) = scopes
            .iter()
            .enumerate()
            .find(|(_, (level, id))| *level == assignment.scope_level && id == &assignment.scope_id)
        {
            match best.get(assignment.field.as_str()) {
                Some((_, priority)) if *priority > index => {}
                _ => {
                    best.insert(&assignment.field, (assignment, index));
                }
            }
        }
    }
    best.into_values()
        .map(|(assignment, _)| assignment)
        .collect()
}

fn extract(vendor: &str, field: &str, config: &Value) -> Option<Value> {
    let (root, value) = if let Some(native) = config.get("native") {
        (native, native)
    } else {
        (config, config)
    };
    let vendor = Vendor::parse(vendor)?;
    let path = match (vendor, field) {
        (Tachyon, "ntp") => "/services/ntp/servers/0",
        (Tachyon, "syslog")
            if value.pointer("/services/remote_syslog/enabled") != Some(&Value::Bool(false)) =>
        {
            "/services/remote_syslog/server"
        }
        (Tachyon, "snmp")
            if value.pointer("/services/snmp/enabled") != Some(&Value::Bool(false))
                && value.pointer("/services/snmp/v2/ro/enabled") != Some(&Value::Bool(false)) =>
        {
            "/services/snmp/v2/ro/community"
        }
        (Cambium, "ntp") => {
            return nonempty(
                root.get("systemNtpServerPrimaryIP")
                    .or_else(|| root.pointer("/device_props/systemNtpServerPrimaryIP")),
            );
        }
        (Cambium, "syslog")
            if root
                .get("syslogServerTypeFirst")
                .or_else(|| root.pointer("/device_props/syslogServerTypeFirst"))
                .and_then(Value::as_str)
                != Some("0") =>
        {
            return nonempty(
                root.get("syslogServerIPFirst")
                    .or_else(|| root.pointer("/device_props/syslogServerIPFirst")),
            );
        }
        (Cambium, "snmp") => {
            return nonempty(
                root.get("snmpReadOnlyCommunity")
                    .or_else(|| root.pointer("/device_props/snmpReadOnlyCommunity")),
            );
        }
        (Ubiquiti, "ntp")
            if root.pointer("/services/ntpClient/enabled") != Some(&Value::Bool(false)) =>
        {
            "/services/ntpClient/server"
        }
        (Ubiquiti, "syslog")
            if root.pointer("/services/systemLog/enabled") != Some(&Value::Bool(false)) =>
        {
            "/services/systemLog/remoteIp"
        }
        (Ubiquiti, "snmp")
            if root.pointer("/services/snmpAgent/enabled") != Some(&Value::Bool(false)) =>
        {
            "/services/snmpAgent/community"
        }
        _ => return extract_core(vendor, field, root),
    };
    nonempty(value.pointer(path))
}

/// Read timezone, DNS, client isolation, and HTTPS-only. Fields without a
/// proven export shape stay unknown.
fn extract_core(vendor: Vendor, field: &str, root: &Value) -> Option<Value> {
    match (vendor, field) {
        (Cambium, "dns") => {
            // Firmware 5.10.3+ exports bridge-mode DNS. Other ePMP timezone,
            // isolation, and web-service keys have unproven value shapes.
            ip_list(
                [
                    "networkBridgeDNSIPAddrPrimary",
                    "networkBridgeDNSIPAddrSecondary",
                ]
                .iter()
                .filter_map(|key| {
                    root.get(*key)
                        .or_else(|| root.pointer(&format!("/device_props/{key}")))
                })
                .filter(|server| server.as_str() != Some("")),
            )
        }
        (Tachyon, "timezone") => {
            let time = root.pointer("/system/time")?;
            let path = if time.get("use_adv_tz")?.as_bool()? {
                "/adv_tz"
            } else {
                "/timezonename"
            };
            nonempty(time.pointer(path))
        }
        (Tachyon, "dns") => {
            let wan = root.pointer("/network/zones/wan")?;
            match wan.get("mode")?.as_str()? {
                "static" => {}
                "dhcp" if wan.pointer("/dhcp/custom_dns") == Some(&Value::Bool(true)) => {}
                _ => return None,
            }
            ip_list(wan.get("dns")?.as_array()?.iter())
        }
        (Ubiquiti, "dns") => ip_list(root.pointer("/network/dnsServers")?.as_array()?.iter()),
        (Ubiquiti, "client_isolation") => {
            // Wave stores isolation per AP-mode interface; a mixed device never matches.
            let flags = root
                .pointer("/wireless/interfaces")?
                .as_array()?
                .iter()
                .filter(|interface| interface.get("apMode") == Some(&Value::Bool(true)))
                .map(|interface| {
                    interface
                        .get("clientIsolation")
                        .filter(|flag| flag.is_boolean())
                })
                .collect::<Option<Vec<_>>>()?;
            let first = flags.first()?;
            Some(if flags.iter().all(|flag| flag == first) {
                (*first).clone()
            } else {
                Value::Array(flags.into_iter().cloned().collect())
            })
        }
        _ => None,
    }
}

/// A nonempty list of IP address strings, or nothing when any entry is not an IP.
fn ip_list<'a>(servers: impl Iterator<Item = &'a Value>) -> Option<Value> {
    let servers = servers
        .map(|server| {
            server
                .as_str()
                .filter(|server| server.trim().parse::<std::net::IpAddr>().is_ok())
                .map(|server| Value::String(server.trim().to_owned()))
        })
        .collect::<Option<Vec<_>>>()?;
    (!servers.is_empty()).then_some(Value::Array(servers))
}

fn nonempty(value: Option<&Value>) -> Option<Value> {
    value
        .filter(|v| v.as_str().is_some_and(|s| !s.trim().is_empty()))
        .cloned()
}

fn response(items: Vec<Item>, filters: &Filters) -> Response {
    let summary = Summary {
        compliant: items
            .iter()
            .filter(|i| i.status == Status::Compliant)
            .count(),
        drift: items.iter().filter(|i| i.status == Status::Drift).count(),
        unknown: items.iter().filter(|i| i.status == Status::Unknown).count(),
        total: items.len(),
    };
    let filtered: Vec<Item> = items
        .into_iter()
        .filter(|i| {
            filters
                .status
                .as_deref()
                .is_none_or(|s| s == "all" || status_name(i.status) == s)
        })
        .collect();
    let total = filtered.len();
    let offset = filters.offset.unwrap_or(0);
    let limit = filters.limit.unwrap_or(50).clamp(1, 200);
    let page: Vec<Item> = filtered.into_iter().skip(offset).take(limit).collect();
    let next_offset = (offset + page.len() < total).then_some(offset + page.len());
    Response {
        summary,
        items: page,
        next_offset,
        total,
    }
}

fn status_name(status: Status) -> &'static str {
    match status {
        Status::Compliant => "compliant",
        Status::Drift => "drift",
        Status::Unknown => "unknown",
    }
}

pub(crate) fn router(store: SecretStore) -> Router {
    Router::new()
        .route("/api/standards/drift", get(get_drift))
        .with_state(store)
}

async fn get_drift(State(store): State<SecretStore>, uri: Uri) -> Result<Json<Response>, Error> {
    let filters = parse_filters(uri.query().unwrap_or_default());
    let now_ms = jiff::Timestamp::now().as_millisecond();
    Ok(Json(store.evaluate_fleet_drift(&filters, now_ms).await?))
}

fn parse_filters(query: &str) -> Filters {
    let mut filters = Filters {
        offset: None,
        limit: None,
        device_id: None,
        vendor: None,
        status: None,
        max_age_seconds: None,
    };
    for (key, value) in url::form_urlencoded::parse(query.as_bytes()) {
        match key.as_ref() {
            "offset" => filters.offset = value.parse().ok(),
            "limit" => filters.limit = value.parse().ok(),
            "device_id" => filters.device_id = value.parse().ok(),
            "vendor" => filters.vendor = Some(value.into_owned()),
            "status" if matches!(value.as_ref(), "compliant" | "drift" | "unknown" | "all") => {
                filters.status = Some(value.into_owned());
            }
            "max_age_seconds" => filters.max_age_seconds = value.parse().ok(),
            _ => {}
        }
    }
    filters
}

impl IntoResponse for Error {
    fn into_response(self) -> HttpResponse {
        tracing::error!("standards.drift_unavailable: {self}");
        (
            StatusCode::SERVICE_UNAVAILABLE,
            Json(json!({"detail":"Fleet compliance is unavailable."})),
        )
            .into_response()
    }
}

#[cfg(test)]
#[path = "eval_tests.rs"]
mod tests;
