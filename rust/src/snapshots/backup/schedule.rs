use std::{sync::Arc, time::Duration};

use tokio::{
    sync::RwLock,
    time::{MissedTickBehavior, interval},
};

use super::{Backups, Error, clock};

const DAY_MS: i64 = 86_400_000;
const FIRST_BACKUP_DELAY_SECS: i64 = 3_600;

impl Backups {
    pub(crate) async fn run_schedule(&self, gate: Arc<RwLock<()>>) {
        let mut stopping = self.stopping.subscribe();
        let mut scan = interval(Duration::from_secs(1));
        scan.set_missed_tick_behavior(MissedTickBehavior::Skip);
        let maintenance = async {
            let mut cursor = 0;
            loop {
                scan.tick().await;
                if self.workers.available_permits() == 0 {
                    continue;
                }
                if self.schedule_batch(&gate, &mut cursor).await.is_err() {
                    tracing::warn!("backup.schedule_scan_failed");
                }
            }
        };
        tokio::select! {
            biased;
            _ = stopping.wait_for(Option::is_some) => {},
            () = maintenance => {},
        }
    }

    async fn schedule_batch(&self, gate: &Arc<RwLock<()>>, cursor: &mut i64) -> Result<(), Error> {
        let Ok(permit) = Arc::clone(gate).try_read_owned() else {
            return Ok(());
        };
        let permit = Arc::new(permit);
        let now = clock().utc_ms;
        let cutoff = now - DAY_MS;
        let due: Vec<(i64, String)> = sqlx::query_as(
            "SELECT d.id, d.ip FROM devices d
             JOIN secret_versions s ON s.secret_id = d.secret_id AND s.version = d.secret_version
             LEFT JOIN config_backup_status b ON b.device_id = d.id
             WHERE d.id > ? AND d.vendor = 'tachyon' COLLATE NOCASE AND s.state = 'verified'
               AND d.pending_fingerprint IS NULL AND d.pinned_fingerprint IS NOT NULL
               AND length(d.verified_serial) > 0 AND d.pin_approved_at <= ?
               AND (b.last_success_at IS NULL OR b.last_success_at <= ?)
               AND NOT EXISTS (
                   SELECT 1 FROM queue_jobs q JOIN queue_backup_jobs b2 ON b2.job_id = q.id
                   WHERE q.operation_key >= ('backup:' || d.id || ':0:daily-')
                     AND q.operation_key < ('backup:' || d.id || ':0:daily.')
                     AND q.updated_at > ? AND b2.result IS NOT NULL
               )
             ORDER BY d.id LIMIT 32",
        )
        .bind(*cursor)
        .bind(now.div_euclid(1_000) - FIRST_BACKUP_DELAY_SECS)
        .bind(cutoff)
        .bind(cutoff)
        .fetch_all(&self.store.database)
        .await?;
        if due.is_empty() {
            *cursor = 0;
        }
        for (id, ip) in due {
            if self.workers.available_permits() == 0 {
                break;
            }
            *cursor = id;
            let Ok(ip) = ip.parse() else {
                tracing::warn!(device_id = id, "backup.schedule_invalid_target");
                continue;
            };
            let key = format!("backup:{id}:0:daily-{}", now.div_euclid(DAY_MS));
            match self
                .clone()
                .start(
                    ip,
                    id,
                    "system:backup-scheduler".into(),
                    key,
                    Arc::clone(&permit),
                )
                .await
            {
                Ok(_) | Err(Error::Busy | Error::Unverified) => {}
                Err(_) => tracing::warn!(device_id = id, "backup.schedule_admission_failed"),
            }
        }
        Ok(())
    }
}
