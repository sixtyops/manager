//! Two-way SNMP location sync between radio and Manager site assignment.
//!
//! Radio to Manager adopts the observed `sysLocation` as the device site.
//! Manager to Radio only stages a queued config job for `YubiKey` arming; it
//! never writes to the radio itself and never bypasses Global Stop, which
//! the config executor enforces at dispatch.

use std::fmt::Write as _;

use serde_json::{Value, json};
use sha2::{Digest, Sha256};

use crate::auth::InventoryActor;

use super::{Inventory, InventoryError, find_or_create_site};

/// Adopt the radio-reported SNMP location as the device site.
pub(super) async fn sync_site_from_snmp(
    inventory: &Inventory,
    actor: &InventoryActor,
    device_id: i64,
) -> Result<Value, InventoryError> {
    if !actor.is_admin() {
        return Err(InventoryError::Forbidden);
    }
    let mut tx = inventory
        .store
        .database
        .begin_with("BEGIN IMMEDIATE")
        .await?;
    let (observed, previous_site): (Option<String>, i64) =
        sqlx::query_as("SELECT observed_snmp_location, site_id FROM devices WHERE id = ?")
            .bind(device_id)
            .fetch_optional(&mut *tx)
            .await?
            .ok_or(InventoryError::Missing)?;
    let observed = observed
        .map(|value| value.trim().to_string())
        .filter(|value| !value.is_empty())
        .ok_or(InventoryError::Input)?;
    let site_id = find_or_create_site(&mut tx, &observed).await?;
    let site_name: String = sqlx::query_scalar("SELECT name FROM sites WHERE id = ?")
        .bind(site_id)
        .fetch_one(&mut *tx)
        .await?;
    let updated =
        sqlx::query("UPDATE devices SET site_id = ? WHERE id = ? AND parent_device_id IS NULL")
            .bind(site_id)
            .bind(device_id)
            .execute(&mut *tx)
            .await?;
    if updated.rows_affected() == 0 {
        return Err(InventoryError::Conflict);
    }
    super::sync_child_sites(&mut tx, device_id, previous_site, site_id).await?;
    actor
        .record(&mut tx, "device.site_synced_from_snmp", device_id)
        .await?;
    tx.commit().await?;
    inventory.revision.send_replace(());
    Ok(json!({
        "device_id": device_id,
        "site_id": site_id,
        "site_name": site_name,
        "observed_snmp_location": observed,
    }))
}

/// Stage a queued SNMP-location write for `YubiKey` arming. The staged job
/// stays `ap_pending` until an operator arms its exact plan digest.
pub(super) async fn stage_snmp_location(
    inventory: &Inventory,
    actor: &InventoryActor,
    device_id: i64,
) -> Result<Value, InventoryError> {
    if !actor.is_admin() {
        return Err(InventoryError::Forbidden);
    }
    let mut tx = inventory
        .store
        .database
        .begin_with("BEGIN IMMEDIATE")
        .await?;
    let row: Option<(i64, String, Option<String>)> = sqlx::query_as(
        "SELECT d.site_id, s.name, d.observed_snmp_location
         FROM devices d JOIN sites s ON s.id = d.site_id WHERE d.id = ?",
    )
    .bind(device_id)
    .fetch_optional(&mut *tx)
    .await?;
    let (site_id, site_name, observed) = row.ok_or(InventoryError::Missing)?;
    let observed = observed
        .map(|value| value.trim().to_string())
        .filter(|value| !value.is_empty())
        .ok_or(InventoryError::Input)?;
    let target_location = site_name.trim().to_string();
    if target_location.eq_ignore_ascii_case("Unassigned")
        || target_location.eq_ignore_ascii_case(&observed)
    {
        return Err(InventoryError::Input);
    }
    let intent_json = json!({
        "kind": "snmp_location",
        "device_id": device_id,
        "target_location": target_location,
        "observed_location": observed,
    })
    .to_string();
    let digest = Sha256::digest(intent_json.as_bytes());
    let mut plan_digest = String::with_capacity(64);
    for byte in digest {
        let _ = write!(plan_digest, "{byte:02x}");
    }
    let window_key: String = sqlx::query_scalar("SELECT strftime('%Y-%m-%d', 'now')")
        .fetch_one(&mut *tx)
        .await?;
    let base_key = format!("snmp-location:{device_id}:{plan_digest}");
    if let Some(existing) = live_staged_job(&mut tx, &base_key).await? {
        return Ok(json!({
            "job_id": existing,
            "plan_digest": plan_digest,
            "window_key": window_key,
            "device_id": device_id,
            "target_location": target_location,
            "observed_location": observed,
        }));
    }
    let operation_key = fresh_operation_key(&mut tx, &base_key).await?;
    let job_id = insert_staged_job(
        &mut tx,
        actor,
        device_id,
        site_id,
        &operation_key,
        digest.as_slice(),
        &intent_json,
    )
    .await?;
    tx.commit().await?;
    inventory.revision.send_replace(());
    Ok(json!({
        "job_id": job_id,
        "plan_digest": plan_digest,
        "window_key": window_key,
        "device_id": device_id,
        "target_location": target_location,
        "observed_location": observed,
    }))
}

/// Return the newest still-live staged job for `base_key`, if any. A
/// finished job (`done`, `failed`, `cancelled`, or stage `held`/`complete`)
/// is not live and must not block re-staging.
async fn live_staged_job(
    tx: &mut sqlx::Transaction<'_, sqlx::Sqlite>,
    base_key: &str,
) -> Result<Option<i64>, InventoryError> {
    Ok(sqlx::query_scalar(
        "SELECT j.id FROM queue_jobs j
         JOIN config_job_admission a ON a.job_id = j.id
         LEFT JOIN config_job_stages s ON s.job_id = j.id
         WHERE (j.operation_key = ? OR j.operation_key LIKE ? || ':%')
           AND j.state IN ('queued', 'claimed', 'dispatching')
           AND a.cancelled_at IS NULL
           AND (s.state IS NULL OR s.state NOT IN ('held', 'complete'))
         ORDER BY j.id DESC LIMIT 1",
    )
    .bind(base_key)
    .bind(base_key)
    .fetch_optional(&mut **tx)
    .await?)
}

/// Return `base_key` for the first stage. Return `base_key:{attempt}` when
/// a prior finished job already uses `base_key`.
async fn fresh_operation_key(
    tx: &mut sqlx::Transaction<'_, sqlx::Sqlite>,
    base_key: &str,
) -> Result<String, InventoryError> {
    let prior: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM queue_jobs
         WHERE operation_key = ? OR operation_key LIKE ? || ':%'",
    )
    .bind(base_key)
    .bind(base_key)
    .fetch_one(&mut **tx)
    .await?;
    Ok(if prior == 0 {
        base_key.to_string()
    } else {
        format!("{base_key}:{prior}")
    })
}

#[allow(clippy::too_many_arguments)]
async fn insert_staged_job(
    tx: &mut sqlx::Transaction<'_, sqlx::Sqlite>,
    actor: &InventoryActor,
    device_id: i64,
    site_id: i64,
    operation_key: &str,
    digest: &[u8],
    intent_json: &str,
) -> Result<i64, InventoryError> {
    let job_id: i64 = sqlx::query_scalar(
        "INSERT INTO queue_jobs (operation_key, site_id, state, created_at, updated_at)
         VALUES (?, ?, 'queued', CAST(unixepoch() * 1000 AS INTEGER),
                 CAST(unixepoch() * 1000 AS INTEGER)) RETURNING id",
    )
    .bind(operation_key)
    .bind(site_id.to_string())
    .fetch_one(&mut **tx)
    .await?;
    let (actor_id, username) = actor.identity();
    let request_id = crate::auth::request_id()?;
    sqlx::query(
        "INSERT INTO config_job_admission
         (job_id, actor_id, actor, request_id, intent_digest, intent_json,
          target_ids, claim_window_ordinal)
         VALUES (?, ?, ?, ?, ?, ?, ?, 1)",
    )
    .bind(job_id)
    .bind(actor_id)
    .bind(username)
    .bind(&request_id)
    .bind(digest)
    .bind(intent_json)
    .bind(format!("[{device_id}]"))
    .execute(&mut **tx)
    .await?;
    sqlx::query(
        "INSERT INTO config_job_stages (job_id, state, stage_targets_json, updated_at)
         VALUES (?, 'ap_pending', ?, CAST(unixepoch() * 1000 AS INTEGER))",
    )
    .bind(job_id)
    .bind(format!("[{device_id}]"))
    .execute(&mut **tx)
    .await?;
    actor
        .record(tx, "device.snmp_location_staged", device_id)
        .await?;
    Ok(job_id)
}

#[cfg(test)]
mod tests {
    use tempfile::TempDir;

    use super::*;
    use crate::bootstrap::inventory::{
        Change,
        tests::{device, inventory},
    };

    async fn fixture(root: &TempDir) -> (Inventory, InventoryActor, i64, i64) {
        let (inventory, operator, site_id) = inventory(root).await;
        let admin = InventoryActor::admin_for_test();
        let id = inventory
            .change(&operator, Change::SaveDevice(None, device(site_id)))
            .await
            .unwrap();
        sqlx::query("UPDATE devices SET observed_snmp_location = 'Radio Tower TX' WHERE id = ?")
            .bind(id)
            .execute(&inventory.store.database)
            .await
            .unwrap();
        (inventory, admin, site_id, id)
    }

    #[tokio::test]
    async fn sync_site_from_snmp_adopts_observed_site_and_audits() {
        let root = TempDir::new().unwrap();
        let (inventory, admin, _site_id, id) = fixture(&root).await;
        let operator = InventoryActor::for_test();
        assert!(matches!(
            sync_site_from_snmp(&inventory, &operator, id).await,
            Err(InventoryError::Forbidden)
        ));
        let result = sync_site_from_snmp(&inventory, &admin, id).await.unwrap();
        assert_eq!(result["device_id"], id);
        assert_eq!(result["site_name"], "Radio Tower TX");
        assert_eq!(result["observed_snmp_location"], "Radio Tower TX");
        let site_id: i64 = result["site_id"].as_i64().unwrap();
        let saved: i64 = sqlx::query_scalar("SELECT site_id FROM devices WHERE id = ?")
            .bind(id)
            .fetch_one(&inventory.store.database)
            .await
            .unwrap();
        assert_eq!(saved, site_id);
        let case_insensitive: i64 = sqlx::query_scalar(
            "SELECT count(*) FROM sites WHERE lower(trim(name)) = 'radio tower tx'",
        )
        .fetch_one(&inventory.store.database)
        .await
        .unwrap();
        assert_eq!(case_insensitive, 1);
        let audited: i64 = sqlx::query_scalar(
            "SELECT count(*) FROM audit_events WHERE action = 'device.site_synced_from_snmp'",
        )
        .fetch_one(&inventory.store.database)
        .await
        .unwrap();
        assert_eq!(audited, 1);
    }

    #[tokio::test]
    async fn linked_cpe_follows_ap_site_and_cannot_sync_independently() {
        let root = TempDir::new().unwrap();
        let (inventory, admin, site_id, ap) = fixture(&root).await;
        let mut child = device(site_id);
        child.role = Some(crate::read_contract::Role::Cpe);
        child.parent_device_id = Some(ap);
        child.ip = "192.0.2.32".parse().unwrap();
        let cpe = inventory
            .change(&admin, Change::SaveDevice(None, child))
            .await
            .unwrap();
        sqlx::query("UPDATE devices SET observed_snmp_location = 'Other' WHERE id = ?")
            .bind(cpe)
            .execute(&inventory.store.database)
            .await
            .unwrap();
        let result = sync_site_from_snmp(&inventory, &admin, ap).await.unwrap();
        assert!(matches!(
            sync_site_from_snmp(&inventory, &admin, cpe).await,
            Err(InventoryError::Conflict)
        ));
        let linked: (i64, i64) =
            sqlx::query_as("SELECT site_id, parent_device_id FROM devices WHERE id = ?")
                .bind(cpe)
                .fetch_one(&inventory.store.database)
                .await
                .unwrap();
        assert_eq!(linked, (result["site_id"].as_i64().unwrap(), ap));
    }

    #[tokio::test]
    async fn stage_snmp_location_queues_real_job_for_arming() {
        let root = TempDir::new().unwrap();
        let (inventory, admin, _site_id, id) = fixture(&root).await;
        let operator = InventoryActor::for_test();
        assert!(matches!(
            stage_snmp_location(&inventory, &operator, id).await,
            Err(InventoryError::Forbidden)
        ));
        let result = stage_snmp_location(&inventory, &admin, id).await.unwrap();
        let job_id = result["job_id"].as_i64().unwrap();
        let plan_digest = result["plan_digest"].as_str().unwrap();
        assert_eq!(plan_digest.len(), 64);
        assert!(
            plan_digest
                .chars()
                .all(|ch| ch.is_ascii_hexdigit() && !ch.is_ascii_uppercase())
        );
        assert_eq!(result["window_key"].as_str().unwrap().len(), 10);
        assert_eq!(result["target_location"], "Test site");
        assert_eq!(result["observed_location"], "Radio Tower TX");
        let queued: (String, String) =
            sqlx::query_as("SELECT operation_key, state FROM queue_jobs WHERE id = ?")
                .bind(job_id)
                .fetch_one(&inventory.store.database)
                .await
                .unwrap();
        assert_eq!(queued.0, format!("snmp-location:{id}:{plan_digest}"));
        assert_eq!(queued.1, "queued");
        let admitted: (i64, String, Vec<u8>, String, i64) = sqlx::query_as(
            "SELECT actor_id, intent_json, intent_digest, target_ids,
                    claim_window_ordinal
             FROM config_job_admission WHERE job_id = ?",
        )
        .bind(job_id)
        .fetch_one(&inventory.store.database)
        .await
        .unwrap();
        assert_eq!(admitted.0, 2);
        assert_eq!(admitted.3, format!("[{id}]"));
        assert_eq!(admitted.4, 1);
        assert_eq!(admitted.2.len(), 32);
        let intent: Value = serde_json::from_str(&admitted.1).unwrap();
        assert_eq!(intent["kind"], "snmp_location");
        assert_eq!(intent["target_location"], "Test site");
        let staged: (String, String) = sqlx::query_as(
            "SELECT state, stage_targets_json FROM config_job_stages WHERE job_id = ?",
        )
        .bind(job_id)
        .fetch_one(&inventory.store.database)
        .await
        .unwrap();
        assert_eq!(staged, ("ap_pending".into(), format!("[{id}]")));
    }

    #[tokio::test]
    async fn restage_reuses_live_job_but_replaces_finished_job() {
        let root = TempDir::new().unwrap();
        let (inventory, admin, _site_id, id) = fixture(&root).await;
        let first = stage_snmp_location(&inventory, &admin, id).await.unwrap();
        let first_id = first["job_id"].as_i64().unwrap();
        // A live `queued` job is reused.
        let again = stage_snmp_location(&inventory, &admin, id).await.unwrap();
        assert_eq!(again["job_id"].as_i64().unwrap(), first_id);
        // A finished job must not block re-staging the same plan.
        sqlx::query("UPDATE queue_jobs SET state = 'failed' WHERE id = ?")
            .bind(first_id)
            .execute(&inventory.store.database)
            .await
            .unwrap();
        let restaged = stage_snmp_location(&inventory, &admin, id).await.unwrap();
        let restaged_id = restaged["job_id"].as_i64().unwrap();
        assert_ne!(restaged_id, first_id);
        assert_eq!(restaged["plan_digest"], first["plan_digest"]);
        let restaged_key: String =
            sqlx::query_scalar("SELECT operation_key FROM queue_jobs WHERE id = ?")
                .bind(restaged_id)
                .fetch_one(&inventory.store.database)
                .await
                .unwrap();
        assert_eq!(
            restaged_key,
            format!(
                "snmp-location:{id}:{}:1",
                first["plan_digest"].as_str().unwrap()
            )
        );
        // The replacement is live, so the next stage reuses it.
        let third = stage_snmp_location(&inventory, &admin, id).await.unwrap();
        assert_eq!(third["job_id"].as_i64().unwrap(), restaged_id);
    }
}
