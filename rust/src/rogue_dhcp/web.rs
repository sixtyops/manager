use std::net::IpAddr;

use axum::{
    Extension, Json, Router,
    extract::{Path, Query, State},
    http::StatusCode,
    response::IntoResponse,
    routing::{get, post},
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sqlx::{FromRow, SqlitePool};

use super::{
    CLEARED_ACTION, DETECTED_ACTION, Error, Evidence, Incident, State as IncidentState, observe,
    read_incident_by_operation_key,
};
use crate::auth::Admin;

pub(crate) fn router(pool: SqlitePool) -> Router {
    Router::new()
        .route("/api/rogue-dhcp/incidents", get(list))
        .route("/api/rogue-dhcp/incidents/{operation_key}", get(get_one))
        .with_state(pool)
}

pub(crate) fn admin_router(pool: SqlitePool) -> Router {
    Router::new()
        .route("/api/rogue-dhcp/evidence", post(post_evidence))
        .with_state(pool)
}

#[derive(Deserialize)]
struct ListQuery {
    offset: Option<i64>,
    limit: Option<i64>,
    state: Option<String>,
    device_id: Option<i64>,
    site_id: Option<i64>,
}

#[derive(Serialize)]
struct IncidentItem {
    #[serde(flatten)]
    incident: Incident,
    device_ip: String,
    vendor: String,
    model: String,
    site_name: String,
}

#[derive(Serialize)]
struct Listing {
    summary: Summary,
    items: Vec<IncidentItem>,
    next_offset: Option<i64>,
    total: i64,
}

#[derive(Serialize)]
struct Summary {
    detected: i64,
    cleared: i64,
    clear: i64,
    total: i64,
}

#[derive(FromRow)]
struct IncidentRow {
    id: i64,
    operation_key: String,
    device_id: i64,
    site_id: i64,
    state: String,
    rogue_server_ip: Option<String>,
    evidence_count: i64,
    detected_at_ms: Option<i64>,
    cleared_at_ms: Option<i64>,
    last_evidence_at_ms: i64,
    device_ip: String,
    vendor: String,
    model: String,
    site_name: String,
}

impl TryFrom<IncidentRow> for IncidentItem {
    type Error = Error;
    fn try_from(row: IncidentRow) -> Result<Self, Self::Error> {
        let state = match row.state.as_str() {
            "detected" => IncidentState::Detected,
            "cleared" => IncidentState::Cleared,
            "clear" => IncidentState::Clear,
            _ => return Err(Error::CorruptState),
        };
        Ok(Self {
            incident: Incident {
                id: row.id,
                operation_key: row.operation_key,
                device_id: row.device_id,
                site_id: row.site_id,
                state,
                rogue_server_ip: row.rogue_server_ip,
                evidence_count: row.evidence_count,
                detected_at_ms: row.detected_at_ms,
                cleared_at_ms: row.cleared_at_ms,
                last_evidence_at_ms: row.last_evidence_at_ms,
            },
            device_ip: row.device_ip,
            vendor: row.vendor,
            model: row.model,
            site_name: row.site_name,
        })
    }
}

async fn list(
    State(pool): State<SqlitePool>,
    Query(query): Query<ListQuery>,
) -> Result<Json<Listing>, ApiError> {
    let offset = query.offset.unwrap_or(0).max(0);
    let limit = query.limit.unwrap_or(50).clamp(1, 200);
    let state = query.state.as_deref().unwrap_or("all");
    if !matches!(state, "all" | "detected" | "cleared" | "clear")
        || query.device_id.is_some_and(|id| id <= 0)
        || query.site_id.is_some_and(|id| id <= 0)
    {
        return Err(ApiError::BadRequest);
    }
    let mut tx = pool.begin().await.map_err(|_| ApiError::Internal)?;
    let detected = count(&mut tx, "detected", query.device_id, query.site_id).await?;
    let cleared = count(&mut tx, "cleared", query.device_id, query.site_id).await?;
    let clear = count(&mut tx, "clear", query.device_id, query.site_id).await?;
    let total = count_filtered(&mut tx, state, query.device_id, query.site_id).await?;
    let rows = sqlx::query_as::<_, IncidentRow>("SELECT r.id, r.operation_key, r.device_id, r.site_id, r.state, r.rogue_server_ip, r.evidence_count, r.detected_at_ms, r.cleared_at_ms, r.last_evidence_at_ms, d.ip AS device_ip, d.vendor, d.model, s.name AS site_name FROM rogue_dhcp_incidents r JOIN devices d ON d.id=r.device_id JOIN sites s ON s.id=r.site_id WHERE (?1='all' OR r.state=?1) AND (?2 IS NULL OR r.device_id=?2) AND (?3 IS NULL OR r.site_id=?3) ORDER BY r.id DESC LIMIT ?4 OFFSET ?5")
        .bind(state).bind(query.device_id).bind(query.site_id).bind(limit).bind(offset).fetch_all(&mut *tx).await.map_err(|_| ApiError::Internal)?;
    tx.commit().await.map_err(|_| ApiError::Internal)?;
    let items = rows
        .into_iter()
        .map(IncidentItem::try_from)
        .collect::<Result<Vec<_>, _>>()
        .map_err(|_| ApiError::Internal)?;
    let page_end = offset + i64::try_from(items.len()).map_err(|_| ApiError::Internal)?;
    let next_offset = (page_end < total).then_some(page_end);
    Ok(Json(Listing {
        summary: Summary {
            detected,
            cleared,
            clear,
            total: detected + cleared + clear,
        },
        items,
        next_offset,
        total,
    }))
}

async fn count(
    tx: &mut sqlx::Transaction<'_, sqlx::Sqlite>,
    state: &str,
    device: Option<i64>,
    site: Option<i64>,
) -> Result<i64, ApiError> {
    sqlx::query_scalar("SELECT count(*) FROM rogue_dhcp_incidents WHERE state=?1 AND (?2 IS NULL OR device_id=?2) AND (?3 IS NULL OR site_id=?3)").bind(state).bind(device).bind(site).fetch_one(&mut **tx).await.map_err(|_| ApiError::Internal)
}

async fn count_filtered(
    tx: &mut sqlx::Transaction<'_, sqlx::Sqlite>,
    state: &str,
    device: Option<i64>,
    site: Option<i64>,
) -> Result<i64, ApiError> {
    sqlx::query_scalar("SELECT count(*) FROM rogue_dhcp_incidents WHERE (?1='all' OR state=?1) AND (?2 IS NULL OR device_id=?2) AND (?3 IS NULL OR site_id=?3)").bind(state).bind(device).bind(site).fetch_one(&mut **tx).await.map_err(|_| ApiError::Internal)
}

async fn get_one(
    State(pool): State<SqlitePool>,
    Path(key): Path<String>,
) -> Result<Json<Incident>, ApiError> {
    read_incident_by_operation_key(&pool, &key)
        .await
        .map_err(ApiError::from)?
        .map(Json)
        .ok_or(ApiError::NotFound)
}

#[derive(Deserialize)]
struct EvidenceRequest {
    device_id: i64,
    site_id: i64,
    operation_key: String,
    kind: String,
    server_ip: Option<String>,
    observed_at_ms: Option<i64>,
}

async fn post_evidence(
    State(pool): State<SqlitePool>,
    Extension(admin): Extension<Admin>,
    Json(body): Json<EvidenceRequest>,
) -> Result<axum::response::Response, ApiError> {
    if body.device_id <= 0
        || body.site_id <= 0
        || body.operation_key.is_empty()
        || body.operation_key.len() > 128
    {
        return Err(ApiError::BadRequest);
    }
    let now = body
        .observed_at_ms
        .unwrap_or_else(|| jiff::Timestamp::now().as_millisecond());
    let evidence = match body.kind.as_str() {
        "rogue" => Evidence::Rogue {
            server_ip: body
                .server_ip
                .as_deref()
                .ok_or(ApiError::BadRequest)?
                .parse::<IpAddr>()
                .map_err(|_| ApiError::BadRequest)?,
            observed_at_ms: now,
        },
        "clear" => Evidence::Clear {
            observed_at_ms: now,
        },
        "missing" => Evidence::Missing,
        _ => return Err(ApiError::BadRequest),
    };
    let outcome = observe(
        &pool,
        body.device_id,
        body.site_id,
        &body.operation_key,
        evidence,
    )
    .await
    .map_err(ApiError::from)?;
    if outcome.alert_emitted
        && let Some(incident) = &outcome.incident
    {
        let action = if outcome.state == IncidentState::Detected {
            DETECTED_ACTION
        } else {
            CLEARED_ACTION
        };
        let detail = json!({"incident_id": incident.id, "site_id": incident.site_id, "state": incident.state, "rogue_server_ip": incident.rogue_server_ip});
        sqlx::query("INSERT INTO audit_events (actor, request_id, action, target, detail_json) VALUES (?1, ?2, ?3, ?4, ?5)").bind(admin.username()).bind(admin.request_id()).bind(action).bind(incident.device_id.to_string()).bind(detail.to_string()).execute(&pool).await.map_err(|_| ApiError::Internal)?;
    }
    let status = if outcome.alert_emitted
        || (outcome.incident.is_some()
            && !outcome.deduplicated
            && outcome.state != IncidentState::Unknown)
    {
        StatusCode::CREATED
    } else {
        StatusCode::OK
    };
    Ok((status, Json(json!({"state": outcome.state, "incident": outcome.incident, "alert_emitted": outcome.alert_emitted, "deduplicated": outcome.deduplicated}))).into_response())
}

#[derive(Debug)]
enum ApiError {
    BadRequest,
    NotFound,
    Unknown,
    Internal,
}
impl From<Error> for ApiError {
    fn from(error: Error) -> Self {
        match error {
            Error::Input => Self::BadRequest,
            Error::UnknownDeviceOrSite => Self::Unknown,
            _ => Self::Internal,
        }
    }
}
impl IntoResponse for ApiError {
    fn into_response(self) -> axum::response::Response {
        let (status, message) = match self {
            Self::BadRequest => (StatusCode::BAD_REQUEST, "Invalid rogue DHCP request."),
            Self::NotFound => (StatusCode::NOT_FOUND, "Rogue DHCP incident not found."),
            Self::Unknown => (StatusCode::NOT_FOUND, "Device or site not found."),
            Self::Internal => (
                StatusCode::INTERNAL_SERVER_ERROR,
                "Rogue DHCP request failed.",
            ),
        };
        (
            status,
            Json(Value::Object(
                [(String::from("detail"), Value::String(message.into()))]
                    .into_iter()
                    .collect(),
            )),
        )
            .into_response()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use sqlx::sqlite::SqliteConnectOptions;

    #[tokio::test]
    async fn incident_listing_pages_two_thousand_rows_in_id_order() {
        let directory = tempfile::tempdir().unwrap();
        let pool = SqlitePool::connect_with(
            SqliteConnectOptions::new()
                .filename(directory.path().join("scale.db"))
                .create_if_missing(true),
        )
        .await
        .unwrap();
        sqlx::migrate!().run(&pool).await.unwrap();
        sqlx::query("INSERT INTO sites (id, name) VALUES (1, 'Scale site')")
            .execute(&pool)
            .await
            .unwrap();
        for id in 1..=2_000_i64 {
            let secret_id = format!("secret-{id}");
            sqlx::query("INSERT INTO secret_versions VALUES (?, 1, 'verified', 1, '')")
                .bind(&secret_id)
                .execute(&pool)
                .await
                .unwrap();
            sqlx::query("INSERT INTO devices (id, ip, site_id, vendor, model, role, secret_id, secret_version) VALUES (?, ?, 1, 'tachyon', 'TNA-301', 'ap', ?, 1)").bind(id).bind(format!("10.0.{}.{}", id / 255, id % 255)).bind(&secret_id).execute(&pool).await.unwrap();
            sqlx::query("INSERT INTO rogue_dhcp_incidents (id, operation_key, device_id, site_id, state, rogue_server_ip, evidence_count, detected_at_ms, last_evidence_at_ms) VALUES (?, ?, ?, 1, 'detected', '198.51.100.44', 1, ?, ?)").bind(id).bind(format!("incident-{id}" )).bind(id).bind(id * 1_000).bind(id * 1_000).execute(&pool).await.unwrap();
        }
        let Json(first) = list(
            State(pool.clone()),
            Query(ListQuery {
                offset: None,
                limit: Some(200),
                state: None,
                device_id: None,
                site_id: None,
            }),
        )
        .await
        .unwrap();
        assert_eq!(first.summary.total, 2_000);
        assert_eq!(first.total, 2_000);
        assert_eq!(first.items.len(), 200);
        assert_eq!(first.items[0].incident.id, 2_000);
        assert_eq!(first.items[199].incident.id, 1_801);
        assert_eq!(first.next_offset, Some(200));
        let Json(last) = list(
            State(pool),
            Query(ListQuery {
                offset: Some(1_800),
                limit: Some(500),
                state: Some("detected".into()),
                device_id: None,
                site_id: Some(1),
            }),
        )
        .await
        .unwrap();
        assert_eq!(last.summary.detected, 2_000);
        assert_eq!(last.items.len(), 200);
        assert_eq!(last.items[0].incident.id, 200);
        assert_eq!(last.next_offset, None);
    }
}
