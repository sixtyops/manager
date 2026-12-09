use sqlx::{Sqlite, Transaction};

use crate::queue::backup::retry_cutoff;

const KEEP_VERSIONS: i64 = 50;

pub(super) async fn prune(
    tx: &mut Transaction<'_, Sqlite>,
    device_id: i64,
    now: i64,
) -> sqlx::Result<()> {
    let link_columns: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM pragma_table_info('config_write_attempts')
         WHERE name IN ('pre_push_id', 'post_push_id')",
    )
    .fetch_one(&mut **tx)
    .await?;
    let mut query = sqlx::QueryBuilder::new(
        "DELETE FROM config_snapshots AS s WHERE device_id = ?1
         AND id < (SELECT id FROM config_snapshots WHERE device_id = ?1
                   ORDER BY id DESC LIMIT 1 OFFSET ?2)
         AND NOT EXISTS (
             SELECT 1 FROM queue_jobs q JOIN queue_backup_jobs b ON b.job_id = q.id
             WHERE q.operation_key >= ('backup:' || s.device_id || ':')
               AND q.operation_key < ('backup:' || s.device_id || ';')
               AND b.device_id = s.device_id AND json_extract(b.result, '$.id') = s.id
               AND (q.state NOT IN ('done', 'failed') OR q.updated_at > ?3)
         )",
    );
    if link_columns == 2 {
        query.push(
            " AND NOT EXISTS (SELECT 1 FROM config_write_attempts a
                              WHERE a.pre_push_id = s.id OR a.post_push_id = s.id)",
        );
    } else {
        query.push(
            " AND NOT EXISTS (SELECT 1 FROM config_write_attempts a
                              WHERE a.target_id = s.device_id AND a.outcome IS NULL)",
        );
    }
    query
        .build()
        .bind(device_id)
        .bind(KEEP_VERSIONS - 1)
        .bind(retry_cutoff(now))
        .execute(&mut **tx)
        .await?;
    Ok(())
}
