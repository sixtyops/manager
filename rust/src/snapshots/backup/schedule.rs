use std::{sync::Arc, time::Duration};

use futures_util::TryStreamExt;
use tokio::{
    sync::RwLock,
    time::{MissedTickBehavior, interval, sleep},
};

use crate::{bootstrap::write_gate::SharedWritePermit, queue::backup::DAILY_INTERVAL_MS};

use super::{Backups, Error};

const FIRST_BACKUP_DELAY_SECS: i64 = 3_600;
const STALE_BACKUP_AFTER_MS: i64 = 36 * 60 * 60 * 1_000;
const STALE_BACKUP_REPEAT: Duration = Duration::from_hours(1);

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
            () = self.monitor_stale_backups() => {},
        }
    }

    async fn monitor_stale_backups(&self) {
        loop {
            // Wait even after startup so restarts cannot repeat an alert early.
            sleep(STALE_BACKUP_REPEAT).await;
            if self
                .report_stale_backups(self.clock().utc_ms)
                .await
                .is_err()
            {
                tracing::warn!("backup.stale_scan_failed");
            }
        }
    }

    pub(super) async fn report_stale_backups(&self, now: i64) -> sqlx::Result<()> {
        let cutoff = now.saturating_sub(STALE_BACKUP_AFTER_MS);
        let mut stale = sqlx::query_as::<_, (i64, Option<i64>)>(
            "SELECT d.id, b.last_success_at FROM devices d
             LEFT JOIN config_backup_status b ON b.device_id = d.id
             LEFT JOIN secret_versions s ON s.secret_id = d.secret_id AND s.version = d.secret_version
             WHERE d.vendor = 'tachyon' COLLATE NOCASE
               AND (b.last_success_at < ?
                    OR (b.last_success_at IS NULL AND s.state = 'verified'
                        AND d.pending_fingerprint IS NULL AND d.pinned_fingerprint IS NOT NULL
                        AND length(d.verified_serial) > 0 AND d.pin_approved_at <= ?))
             ORDER BY d.id",
        )
        .bind(cutoff)
        .bind(cutoff.saturating_sub(1).div_euclid(1_000))
        .fetch(&self.store.database);
        while let Some((device_id, last_success_at)) = stale.try_next().await? {
            tracing::error!(name: "backup.stale", device_id, last_success_at, "backup.stale");
        }
        Ok(())
    }

    async fn schedule_batch(&self, gate: &Arc<RwLock<()>>, cursor: &mut i64) -> Result<(), Error> {
        let Ok(permit) = Arc::clone(gate).try_read_owned() else {
            return Ok(());
        };
        let permit = Arc::new(permit);
        let now = self.clock().utc_ms;
        let due = self.due_backups(*cursor, now).await?;
        if due.is_empty() {
            *cursor = 0;
        }
        for (id, ip) in due {
            if self.workers.available_permits() == 0 {
                break;
            }
            *cursor = id;
            if let Err(error) = self
                .start_scheduled(id, &ip, now, Arc::clone(&permit))
                .await
                && !matches!(error, Error::Busy | Error::Unverified)
            {
                tracing::warn!(device_id = id, "backup.schedule_admission_failed");
            }
        }
        Ok(())
    }

    pub(super) async fn due_backups(
        &self,
        cursor: i64,
        now: i64,
    ) -> sqlx::Result<Vec<(i64, String)>> {
        let cutoff = now.saturating_sub(DAILY_INTERVAL_MS);
        sqlx::query_as(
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
        .bind(cursor)
        .bind(now.div_euclid(1_000) - FIRST_BACKUP_DELAY_SECS)
        .bind(cutoff)
        .bind(cutoff)
        .fetch_all(&self.store.database)
        .await
    }

    pub(super) async fn start_scheduled(
        &self,
        id: i64,
        ip: &str,
        now: i64,
        permit: SharedWritePermit,
    ) -> Result<(), Error> {
        let Ok(ip) = ip.parse() else {
            tracing::warn!(device_id = id, "backup.schedule_invalid_target");
            return Ok(());
        };
        let key = format!("backup:{id}:0:daily-{}", now.div_euclid(DAILY_INTERVAL_MS));
        self.clone()
            .start(ip, id, "system:backup-scheduler".into(), key, permit)
            .await?;
        Ok(())
    }
}
