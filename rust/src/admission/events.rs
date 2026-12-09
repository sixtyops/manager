use std::collections::BTreeMap;

use serde_json::{Value, json};
use sqlx::SqlitePool;

pub(crate) async fn active_job(
    pool: &SqlitePool,
    last_sent: Option<i64>,
) -> sqlx::Result<Option<(i64, Value)>> {
    let rows = sqlx::query_as::<_, (i64, Option<String>, Option<String>, Option<String>)>(
        "WITH latest AS (
            SELECT a.job_id, a.target_ids
            FROM config_job_admission a JOIN queue_jobs j ON j.id = a.job_id
            WHERE j.state IN ('queued', 'claimed', 'dispatching', 'uncertain')
            ORDER BY a.job_id DESC LIMIT 1
         )
         SELECT latest.job_id, d.ip, d.role, parent.ip
         FROM latest
         LEFT JOIN json_each(latest.target_ids) target
         LEFT JOIN devices d ON d.id = target.value
         LEFT JOIN devices parent ON parent.id = d.parent_device_id
         WHERE latest.job_id IS NOT ?
         ORDER BY d.id",
    )
    .bind(last_sent)
    .fetch_all(pool)
    .await?;
    let Some(id) = rows.first().map(|row| row.0) else {
        return Ok(None);
    };
    let mut ap_cpe_map: BTreeMap<String, Vec<String>> = BTreeMap::new();
    let mut roles = BTreeMap::new();
    let mut parents = BTreeMap::new();
    for (_, ip, role, parent) in rows {
        if let Some((ip, role)) = ip.zip(role) {
            if role == "ap" {
                ap_cpe_map.entry(ip.clone()).or_default();
            }
            roles.insert(ip.clone(), role);
            if let Some(parent) = parent {
                ap_cpe_map
                    .entry(parent.clone())
                    .or_default()
                    .push(ip.clone());
                parents.insert(ip, parent);
            }
        }
    }
    Ok(Some((
        id,
        json!({
            "type": "job_started",
            "job_id": id,
            "device_count": roles.len(),
            "firmware_names": [],
            "ap_cpe_map": ap_cpe_map,
            "device_roles": roles,
            "device_parent": parents,
            "bank_mode": "single",
        }),
    )))
}
