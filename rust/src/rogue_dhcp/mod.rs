//! Rogue DHCP detection: verified evidence in, one deduplicated alert out.
//!
//! This module has no device-write path. Its only writes are the incident
//! row and the `audit_events` alert row in one local transaction. See
//! `README.md` in this directory for the state table and failure rules.

use std::net::IpAddr;

use serde::Serialize;
use serde_json::json;
use sqlx::SqlitePool;

#[cfg(test)]
mod tests;

const MAX_OPERATION_KEY: usize = 128;
pub(crate) const DETECTED_ACTION: &str = "rogue_dhcp.detected";
pub(crate) const CLEARED_ACTION: &str = "rogue_dhcp.cleared";
const ACTOR: &str = "system:rogue-dhcp-detector";

/// Detection state for one device. `Unknown` means no episode row exists.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Serialize)]
#[serde(rename_all = "lowercase")]
pub(crate) enum State {
    #[default]
    Unknown,
    Clear,
    Detected,
    Cleared,
}

impl State {
    fn as_str(self) -> &'static str {
        match self {
            Self::Unknown => "unknown",
            Self::Clear => "clear",
            Self::Detected => "detected",
            Self::Cleared => "cleared",
        }
    }

    fn parse(text: &str) -> Result<Self, Error> {
        Ok(match text {
            "clear" => Self::Clear,
            "detected" => Self::Detected,
            "cleared" => Self::Cleared,
            _ => return Err(Error::CorruptState),
        })
    }
}

/// One verified observation, or the absence of one. Callers verify evidence
/// before constructing `Rogue` or `Clear`; unverified input is `Missing`.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum Evidence {
    Rogue {
        server_ip: IpAddr,
        observed_at_ms: i64,
    },
    /// A confirming observation that no rogue server is present.
    Clear {
        observed_at_ms: i64,
    },
    Missing,
}

impl Evidence {
    fn observed_at_ms(self) -> Option<i64> {
        match self {
            Self::Rogue { observed_at_ms, .. } | Self::Clear { observed_at_ms } => {
                Some(observed_at_ms)
            }
            Self::Missing => None,
        }
    }
}

/// A single incident episode, keyed for retry by `operation_key`.
#[derive(Clone, Debug, Eq, PartialEq, Serialize)]
pub(crate) struct Incident {
    pub(crate) id: i64,
    pub(crate) operation_key: String,
    pub(crate) device_id: i64,
    pub(crate) site_id: i64,
    pub(crate) state: State,
    pub(crate) rogue_server_ip: Option<String>,
    pub(crate) evidence_count: i64,
    pub(crate) detected_at_ms: Option<i64>,
    pub(crate) cleared_at_ms: Option<i64>,
    pub(crate) last_evidence_at_ms: i64,
}

/// The result of recording one observation.
#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct Outcome {
    pub(crate) state: State,
    pub(crate) incident: Option<Incident>,
    /// True only when this call created the alert row for a new incident.
    pub(crate) alert_emitted: bool,
    /// True when the observation matched an existing incident or episode.
    pub(crate) deduplicated: bool,
}

#[derive(Debug, thiserror::Error)]
pub(crate) enum Error {
    #[error("Check the rogue DHCP observation fields.")]
    Input,
    #[error("The device or site for the rogue DHCP observation does not exist.")]
    UnknownDeviceOrSite,
    #[error("Stored rogue DHCP state is not recognised.")]
    CorruptState,
    #[error("The rogue DHCP database operation failed.")]
    Database(#[source] sqlx::Error),
}

impl From<sqlx::Error> for Error {
    fn from(source: sqlx::Error) -> Self {
        Self::Database(source)
    }
}

#[derive(sqlx::FromRow)]
struct Row {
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
}

impl Row {
    fn into_incident(self) -> Result<Incident, Error> {
        Ok(Incident {
            id: self.id,
            operation_key: self.operation_key,
            device_id: self.device_id,
            site_id: self.site_id,
            state: State::parse(&self.state)?,
            rogue_server_ip: self.rogue_server_ip,
            evidence_count: self.evidence_count,
            detected_at_ms: self.detected_at_ms,
            cleared_at_ms: self.cleared_at_ms,
            last_evidence_at_ms: self.last_evidence_at_ms,
        })
    }
}

/// The next state for pure transitions. `Missing` changes nothing, and only
/// a confirming `Clear` moves `Detected` to `Cleared`.
fn next_state(current: State, evidence: Evidence) -> State {
    match (current, evidence) {
        (_, Evidence::Missing) => current,
        (_, Evidence::Rogue { .. }) => State::Detected,
        (State::Detected | State::Cleared, Evidence::Clear { .. }) => State::Cleared,
        (_, Evidence::Clear { .. }) => State::Clear,
    }
}

fn validate_key(operation_key: &str) -> Result<(), Error> {
    if operation_key.is_empty() || operation_key.len() > MAX_OPERATION_KEY {
        return Err(Error::Input);
    }
    Ok(())
}

/// Read the current state for a device. No episode row means `Unknown`.
pub(crate) async fn current_state(pool: &SqlitePool, device_id: i64) -> Result<State, Error> {
    Ok(latest(pool, device_id)
        .await?
        .map_or(State::Unknown, |row| row.state))
}

/// Read an incident by its operation key. Callers use this after a lost
/// commit, before retrying the same observation.
pub(crate) async fn read_incident_by_operation_key(
    pool: &SqlitePool,
    operation_key: &str,
) -> Result<Option<Incident>, Error> {
    validate_key(operation_key)?;
    let row: Option<Row> = sqlx::query_as::<_, Row>("SELECT id, operation_key, device_id, site_id, state, rogue_server_ip, evidence_count, detected_at_ms, cleared_at_ms, last_evidence_at_ms FROM rogue_dhcp_incidents WHERE operation_key = ?1")
    .bind(operation_key)
    .fetch_optional(pool)
    .await?;
    row.map_or(Ok(None), |row| row.into_incident().map(Some))
}

async fn latest(pool: &SqlitePool, device_id: i64) -> Result<Option<Incident>, Error> {
    let row: Option<Row> = sqlx::query_as::<_, Row>("SELECT id, operation_key, device_id, site_id, state, rogue_server_ip, evidence_count, detected_at_ms, cleared_at_ms, last_evidence_at_ms FROM rogue_dhcp_incidents WHERE device_id = ?1 ORDER BY id DESC LIMIT 1")
    .bind(device_id)
    .fetch_optional(pool)
    .await?;
    row.map_or(Ok(None), |row| row.into_incident().map(Some))
}

/// Record one observation for a device at a site and return the outcome.
///
/// Writes stay inside Manager's database: an incident row plus, for a new
/// detection or clearing, an `audit_events` alert row claimed in the same
/// `BEGIN IMMEDIATE` transaction. No device is contacted.
pub(crate) async fn observe(
    pool: &SqlitePool,
    device_id: i64,
    site_id: i64,
    operation_key: &str,
    evidence: Evidence,
) -> Result<Outcome, Error> {
    if device_id <= 0 || site_id <= 0 {
        return Err(Error::Input);
    }
    if matches!(evidence, Evidence::Missing) {
        let state = current_state(pool, device_id).await?;
        return Ok(Outcome {
            state,
            incident: None,
            alert_emitted: false,
            deduplicated: false,
        });
    }
    validate_key(operation_key)?;
    let observed_at_ms = evidence.observed_at_ms().ok_or(Error::Input)?;
    let mut tx = pool.begin_with("BEGIN IMMEDIATE").await?;
    let known: bool = sqlx::query_scalar(
        "SELECT EXISTS(SELECT 1 FROM devices WHERE id = ?1) \
         AND EXISTS(SELECT 1 FROM sites WHERE id = ?2)",
    )
    .bind(device_id)
    .bind(site_id)
    .fetch_one(&mut *tx)
    .await?;
    if !known {
        return Err(Error::UnknownDeviceOrSite);
    }
    let outcome = if let Evidence::Rogue { server_ip, .. } = evidence {
        rogue(
            &mut tx,
            device_id,
            site_id,
            operation_key,
            server_ip.to_string(),
            observed_at_ms,
        )
        .await?
    } else {
        clear(&mut tx, device_id, site_id, operation_key, observed_at_ms).await?
    };
    tx.commit().await?;
    if outcome.alert_emitted
        && outcome.state == State::Detected
        && let Some(incident) = &outcome.incident
    {
        tracing::error!(
            name: DETECTED_ACTION,
            incident_id = incident.id,
            operation_key = incident.operation_key.as_str(),
            device_id = incident.device_id,
            site_id = incident.site_id,
            rogue_server_ip = incident.rogue_server_ip.as_deref(),
            "rogue_dhcp.detected"
        );
    }
    Ok(outcome)
}

async fn by_key(
    tx: &mut sqlx::Transaction<'_, sqlx::Sqlite>,
    operation_key: &str,
) -> Result<Option<Incident>, Error> {
    let row: Option<Row> = sqlx::query_as::<_, Row>("SELECT id, operation_key, device_id, site_id, state, rogue_server_ip, evidence_count, detected_at_ms, cleared_at_ms, last_evidence_at_ms FROM rogue_dhcp_incidents WHERE operation_key = ?1")
    .bind(operation_key)
    .fetch_optional(&mut **tx)
    .await?;
    row.map_or(Ok(None), |row| row.into_incident().map(Some))
}

async fn active(
    tx: &mut sqlx::Transaction<'_, sqlx::Sqlite>,
    device_id: i64,
) -> Result<Option<Incident>, Error> {
    let row: Option<Row> = sqlx::query_as::<_, Row>("SELECT id, operation_key, device_id, site_id, state, rogue_server_ip, evidence_count, detected_at_ms, cleared_at_ms, last_evidence_at_ms FROM rogue_dhcp_incidents WHERE device_id = ?1 AND state = 'detected' ORDER BY id DESC LIMIT 1")
    .bind(device_id)
    .fetch_optional(&mut **tx)
    .await?;
    row.map_or(Ok(None), |row| row.into_incident().map(Some))
}

async fn latest_in_tx(
    tx: &mut sqlx::Transaction<'_, sqlx::Sqlite>,
    device_id: i64,
) -> Result<Option<Incident>, Error> {
    let row: Option<Row> = sqlx::query_as::<_, Row>("SELECT id, operation_key, device_id, site_id, state, rogue_server_ip, evidence_count, detected_at_ms, cleared_at_ms, last_evidence_at_ms FROM rogue_dhcp_incidents WHERE device_id = ?1 ORDER BY id DESC LIMIT 1")
    .bind(device_id)
    .fetch_optional(&mut **tx)
    .await?;
    row.map_or(Ok(None), |row| row.into_incident().map(Some))
}

async fn alert(
    tx: &mut sqlx::Transaction<'_, sqlx::Sqlite>,
    action: &str,
    operation_key: &str,
    incident: &Incident,
) -> Result<(), Error> {
    let detail = json!({
        "incident_id": incident.id,
        "operation_key": incident.operation_key,
        "device_id": incident.device_id,
        "site_id": incident.site_id,
        "state": incident.state.as_str(),
        "rogue_server_ip": incident.rogue_server_ip,
        "write_performed": false,
    });
    sqlx::query(
        "INSERT INTO audit_events (actor, request_id, action, target, detail_json) \
         VALUES (?1, ?2, ?3, ?4, ?5)",
    )
    .bind(ACTOR)
    .bind(operation_key)
    .bind(action)
    .bind(incident.device_id.to_string())
    .bind(detail.to_string())
    .execute(&mut **tx)
    .await?;
    Ok(())
}

async fn rogue(
    tx: &mut sqlx::Transaction<'_, sqlx::Sqlite>,
    device_id: i64,
    site_id: i64,
    operation_key: &str,
    server_ip: String,
    observed_at_ms: i64,
) -> Result<Outcome, Error> {
    if let Some(existing) = by_key(tx, operation_key).await? {
        let state = existing.state;
        return Ok(Outcome {
            state,
            incident: Some(existing),
            alert_emitted: false,
            deduplicated: true,
        });
    }
    if let Some(mut existing) = active(tx, device_id).await? {
        sqlx::query(
            "UPDATE rogue_dhcp_incidents SET evidence_count = evidence_count + 1, \
             rogue_server_ip = ?2, last_evidence_at_ms = ?3 WHERE id = ?1",
        )
        .bind(existing.id)
        .bind(&server_ip)
        .bind(observed_at_ms)
        .execute(&mut **tx)
        .await?;
        existing.evidence_count += 1;
        existing.rogue_server_ip = Some(server_ip);
        existing.last_evidence_at_ms = observed_at_ms;
        return Ok(Outcome {
            state: State::Detected,
            incident: Some(existing),
            alert_emitted: false,
            deduplicated: true,
        });
    }
    let id: i64 = sqlx::query_scalar(
        "INSERT INTO rogue_dhcp_incidents \
         (operation_key, device_id, site_id, state, rogue_server_ip, detected_at_ms, last_evidence_at_ms) \
         VALUES (?1, ?2, ?3, 'detected', ?4, ?5, ?5) RETURNING id",
    )
    .bind(operation_key)
    .bind(device_id)
    .bind(site_id)
    .bind(&server_ip)
    .bind(observed_at_ms)
    .fetch_one(&mut **tx)
    .await?;
    let incident = by_key(tx, operation_key)
        .await?
        .ok_or(Error::CorruptState)?;
    if incident.id != id {
        return Err(Error::CorruptState);
    }
    alert(tx, DETECTED_ACTION, operation_key, &incident).await?;
    Ok(Outcome {
        state: State::Detected,
        incident: Some(incident),
        alert_emitted: true,
        deduplicated: false,
    })
}

async fn clear(
    tx: &mut sqlx::Transaction<'_, sqlx::Sqlite>,
    device_id: i64,
    site_id: i64,
    operation_key: &str,
    observed_at_ms: i64,
) -> Result<Outcome, Error> {
    if let Some(mut existing) = active(tx, device_id).await? {
        sqlx::query(
            "UPDATE rogue_dhcp_incidents SET state = 'cleared', cleared_at_ms = ?2, \
             evidence_count = evidence_count + 1, last_evidence_at_ms = ?2 WHERE id = ?1",
        )
        .bind(existing.id)
        .bind(observed_at_ms)
        .execute(&mut **tx)
        .await?;
        existing.state = State::Cleared;
        existing.cleared_at_ms = Some(observed_at_ms);
        existing.evidence_count += 1;
        existing.last_evidence_at_ms = observed_at_ms;
        alert(tx, CLEARED_ACTION, operation_key, &existing).await?;
        return Ok(Outcome {
            state: State::Cleared,
            incident: Some(existing),
            alert_emitted: true,
            deduplicated: false,
        });
    }
    let latest = latest_in_tx(tx, device_id).await?;
    let state = latest.as_ref().map_or(State::Unknown, |row| row.state);
    if state != State::Unknown {
        return Ok(Outcome {
            state: next_state(state, Evidence::Clear { observed_at_ms }),
            incident: latest,
            alert_emitted: false,
            deduplicated: true,
        });
    }
    sqlx::query(
        "INSERT INTO rogue_dhcp_incidents (operation_key, device_id, site_id, state, last_evidence_at_ms) \
         VALUES (?1, ?2, ?3, 'clear', ?4)",
    )
    .bind(operation_key)
    .bind(device_id)
    .bind(site_id)
    .bind(observed_at_ms)
    .execute(&mut **tx)
    .await?;
    Ok(Outcome {
        state: State::Clear,
        incident: by_key(tx, operation_key).await?,
        alert_emitted: false,
        deduplicated: false,
    })
}
