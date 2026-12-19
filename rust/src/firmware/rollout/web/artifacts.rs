//! Pre-start artifact gate shared by the serial step and manual waves.

use super::super::Rollout;
use crate::firmware::{Error, Store, check_blob, targets};

/// SAFETY INVARIANT: before the first claim, every queued digest is stored and intact.
/// A scheduled plan also needs each family's current verified target. A grant does not bypass this.
pub(in crate::firmware) async fn plan_artifacts_ready(store: &Store, rollout: &Rollout) -> bool {
    match check_plan_artifacts(store, rollout).await {
        Ok(ready) => ready,
        Err(error) => {
            tracing::warn!(rollout_id = rollout.id, %error, "firmware.plan_artifacts_unavailable");
            false
        }
    }
}

async fn check_plan_artifacts(store: &Store, rollout: &Rollout) -> Result<bool, Error> {
    let rows: Vec<(String, String, String, Option<i64>)> = sqlx::query_as(
        "SELECT DISTINCT d.vendor, d.family, d.artifact_sha256, a.size
         FROM firmware_rollout_devices d LEFT JOIN firmware_artifacts a ON a.sha256=d.artifact_sha256
         WHERE d.rollout_id=? AND d.status!='succeeded'",
    )
    .bind(rollout.id)
    .fetch_all(&store.database)
    .await?;
    for (vendor, family, sha256, size) in rows {
        let Some(size) = size else { return Ok(false) };
        if !check_blob(store, &sha256, size).await? {
            return Ok(false);
        }
        if rollout.scheduled {
            let Some(source) = store
                .feeds
                .families()
                .find(|f| f.vendor == vendor && f.family == family)
            else {
                return Ok(false);
            };
            let mut conn = store.database.acquire().await?;
            let catalog = targets::catalog(&mut conn, source, store.feeds).await?;
            if catalog.target().is_none_or(|image| image.sha256 != sha256) {
                return Ok(false);
            }
        }
    }
    Ok(true)
}
