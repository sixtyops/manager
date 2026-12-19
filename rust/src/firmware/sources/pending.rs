//! Download and verify an operator-pinned release on demand.
//!
//! The pin stores intent only. This worker binds the executable SHA-256
//! after the vendor metadata, checksum and local blob pass, and only when
//! the pin generation is unchanged.

use super::{ScheduledSync, local_permit, transport};
use crate::firmware::{Error, Store, catalog_types::Release, check_blob};
use serde_json::json;

pub(super) const METADATA_MISSING: &str = "The vendor no longer lists this release.";
pub(super) const CHECKSUM_CHANGED: &str = "The vendor checksum changed.";
const BLOB_MISSING: &str = "The downloaded image is missing or corrupt.";

#[derive(sqlx::FromRow)]
pub(super) struct Intent {
    pub vendor: String,
    pub family: String,
    pub version: String,
    pub checksum: String,
    pub generation: i64,
}

/// Process each durable downloading pin. A restart reads the same rows.
pub(super) async fn run(store: &Store, scheduled: &ScheduledSync<'_>) -> Result<(), Error> {
    let intents = {
        let _permit = scheduled.permit(store).await?;
        load(store).await?
    };
    for intent in intents {
        match fetch(store, scheduled, &intent).await {
            // A normal sync or a firmware write holds the permit. Retry on the next tick.
            Err(Error::Busy) => tracing::info!(
                vendor = intent.vendor,
                family = intent.family,
                "firmware.pending_busy"
            ),
            outcome => settle(store, Some(scheduled), &intent, outcome).await?,
        }
    }
    Ok(())
}

pub(super) async fn load(store: &Store) -> Result<Vec<Intent>, Error> {
    Ok(sqlx::query_as(
        "SELECT vendor,family,pending_version AS version,pending_checksum AS checksum,
            pending_generation AS generation
         FROM firmware_family_targets WHERE pending_state='downloading'",
    )
    .fetch_all(&store.database)
    .await?)
}

async fn fetch(store: &Store, scheduled: &ScheduledSync<'_>, intent: &Intent) -> Result<(), Error> {
    let (source, family) = store
        .feeds
        .sources()
        .find_map(|source| {
            source
                .families()
                .iter()
                .find(|f| f.vendor == intent.vendor && f.family == intent.family)
                .map(|family| (source, family))
        })
        .ok_or_else(|| {
            if super::reserved_families()
                .any(|f| f.vendor == intent.vendor && f.family == intent.family)
            {
                Error::Busy
            } else {
                Error::Conflict(METADATA_MISSING)
            }
        })?;
    let _fetch = store.fetch_permit.try_acquire().map_err(|_| Error::Busy)?;
    let html = transport::page(source, family).await?;
    let releases = tokio::task::spawn_blocking(move || source.parse(family, &html)).await??;
    matching(intent, releases)?
        .download(store, source, None, Some(scheduled), true)
        .await?;
    Ok(())
}

/// Match the fresh vendor row to the saved intent. Fail closed on any change.
pub(super) fn matching(intent: &Intent, releases: Vec<Release>) -> Result<Release, Error> {
    let release = releases
        .into_iter()
        .find(|r| r.family == intent.family && r.version == intent.version)
        .ok_or(Error::Conflict(METADATA_MISSING))?;
    // Cambium publishes no checksum. `Release::record` keeps the first local SHA-256.
    let checksumless = release.vendor == "cambium" && release.checksum.is_empty();
    if release.checksum != intent.checksum && !checksumless {
        return Err(Error::Conflict(CHECKSUM_CHANGED));
    }
    Ok(release)
}

fn reason(error: &Error) -> String {
    match error {
        Error::Io(_) | Error::Database(_) | Error::Task(_) | Error::Auth(_) => {
            "Cannot store the downloaded image.".into()
        }
        other => other.to_string(),
    }
}

async fn verified_digest(store: &Store, intent: &Intent) -> Result<String, Error> {
    let row: Option<(String, i64)> = sqlx::query_as(
        "SELECT sha256,size FROM firmware_releases JOIN firmware_artifacts USING(sha256)
         WHERE vendor=? AND family=? AND version=?",
    )
    .bind(&intent.vendor)
    .bind(&intent.family)
    .bind(&intent.version)
    .fetch_optional(&store.database)
    .await?;
    match row {
        Some((sha, size)) if check_blob(store, &sha, size).await? => Ok(sha),
        _ => Err(Error::Conflict(BLOB_MISSING)),
    }
}

/// Bind the verified digest or record the failure. A stale generation changes nothing.
pub(super) async fn settle(
    store: &Store,
    scheduled: Option<&ScheduledSync<'_>>,
    intent: &Intent,
    outcome: Result<(), Error>,
) -> Result<(), Error> {
    let outcome = match outcome {
        Ok(()) => verified_digest(store, intent).await,
        Err(error) => Err(error),
    };
    let _permit = local_permit(scheduled, store).await?;
    let mut tx = store.database.begin_with("BEGIN IMMEDIATE").await?;
    let target = format!("firmware.target.{}.{}", intent.vendor, intent.family);
    let (changed, action, detail) = match &outcome {
        Ok(sha) => {
            let changed = sqlx::query(
                "UPDATE firmware_family_targets SET pin=?,pending_version=NULL,
                    pending_checksum=NULL,pending_state=NULL,pending_error=NULL
                 WHERE vendor=? AND family=? AND pending_generation=? AND pending_version=?
                   AND pending_state='downloading' AND EXISTS(
                    SELECT 1 FROM firmware_releases r WHERE r.vendor=? AND r.family=?
                    AND r.version=? AND r.sha256=?)",
            )
            .bind(sha)
            .bind(&intent.vendor)
            .bind(&intent.family)
            .bind(intent.generation)
            .bind(&intent.version)
            .bind(&intent.vendor)
            .bind(&intent.family)
            .bind(&intent.version)
            .bind(sha)
            .execute(&mut *tx)
            .await?;
            (
                changed.rows_affected() == 1,
                "firmware.target.verified",
                json!({"version":intent.version,"sha256":sha}),
            )
        }
        Err(error) => {
            let message = reason(error);
            let changed = sqlx::query(
                "UPDATE firmware_family_targets SET pending_state='verify_failed',pending_error=?
                 WHERE vendor=? AND family=? AND pending_generation=? AND pending_version=?
                   AND pending_state='downloading'",
            )
            .bind(&message)
            .bind(&intent.vendor)
            .bind(&intent.family)
            .bind(intent.generation)
            .bind(&intent.version)
            .execute(&mut *tx)
            .await?;
            if changed.rows_affected() == 1 {
                // Same alert as a scheduled sync failure. The catalog freshness clock is unchanged.
                tracing::error!(
                    name: "firmware.sync_failed",
                    vendor = intent.vendor,
                    family = intent.family,
                    version = intent.version,
                    error = message,
                    "firmware.sync_failed"
                );
            }
            (
                changed.rows_affected() == 1,
                "firmware.sync_failed",
                json!({"vendor":intent.vendor,"family":intent.family,
                       "version":intent.version,"error":message}),
            )
        }
    };
    if changed {
        sqlx::query(
            "INSERT INTO audit_events(request_id,action,target,detail_json) VALUES(?,?,?,?)",
        )
        .bind(crate::auth::request_id()?)
        .bind(action)
        .bind(&target)
        .bind(detail.to_string())
        .execute(&mut *tx)
        .await?;
    }
    tx.commit().await?;
    Ok(())
}
