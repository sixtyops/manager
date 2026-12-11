//! Run one scheduled NTP intent in an isolated Manager database.

use std::{cell::Cell, future::Future, sync::Arc, time::Duration};

use serde_json::{Value, json};
use sqlx::SqlitePool;
use tokio::time::Instant;

use crate::{
    admission::{Service, clock},
    auth::{
        Admin,
        standards::drift::{Plan, PlanKey},
    },
    bootstrap::storage::Database,
    config_jobs::worker::Worker,
    read_contract::{Credential, ReadError, Target},
    recovery::SecretStore,
    tachyon::{BENCH_WRITE_REQUESTS, read_ntp_document},
};

/// Evidence from one production worker tick and two device reads.
pub struct Report {
    pub job_id: i64,
    pub transitions: Vec<(String, String, String)>,
    pub state: String,
    pub outbound_write_requests: usize,
    pub before: Value,
    pub after: Value,
}

impl Report {
    /// Require the missing-evidence hold, zero write requests, and identical NTP settings.
    #[must_use]
    pub fn passed(&self) -> bool {
        self.state == "held"
            && self.transitions.last().is_some_and(|(from, to, reason)| {
                from == "ap_pending"
                    && to == "held"
                    && reason == "required config gate evidence source unavailable"
            })
            && self.outbound_write_requests == 0
            && self.before == self.after
    }
}

/// Report the bench operation that failed without including device or credential data.
#[derive(Debug, thiserror::Error)]
#[error("Bench failed during {0}.")]
pub struct BenchError(&'static str);

/// Run against one owner-reserved Tachyon AP. Use an approved pin and exact identity.
/// The transport records and refuses unexpected config POSTs.
///
/// # Errors
///
/// Returns a redacted error if a read, fixture setup, admission, or worker tick fails.
pub async fn run(
    target: &Target<'_>,
    credential: &Credential<'_>,
    firmware: &str,
    server: &str,
) -> Result<Report, BenchError> {
    run_with(target, credential, firmware, server, || async {
        let target = Target {
            deadline: Instant::now() + Duration::from_secs(10),
            ..*target
        };
        let document = tokio::time::timeout_at(
            target.deadline,
            read_ntp_document(&target, credential, firmware),
        )
        .await
        .map_err(|_| ReadError::Deadline)??;
        document
            .pointer("/services/ntp")
            .filter(|ntp| ntp.pointer("/servers/0").is_some_and(Value::is_string))
            .cloned()
            .ok_or(ReadError::InvalidResponse)
    })
    .await
}

async fn run_with<F: Future<Output = Result<Value, ReadError>>>(
    target: &Target<'_>,
    credential: &Credential<'_>,
    firmware: &str,
    server: &str,
    mut read: impl FnMut() -> F,
) -> Result<Report, BenchError> {
    let directory = tempfile::tempdir().map_err(|_| BenchError("workspace creation"))?;
    let database = Database::open(&directory.path().join("data/manager.db"))
        .await
        .map_err(|_| BenchError("database setup"))?;
    let pool = database.pool();
    let admission = Service::open(pool)
        .await
        .map_err(|_| BenchError("queue setup"))?;
    let store = SecretStore::open(
        pool.clone(),
        directory.path().join("keys"),
        directory.path().join("backups"),
    )
    .await
    .map_err(|_| BenchError("secret store setup"))?;
    let before = read().await.map_err(|_| BenchError("initial NTP read"))?;
    seed(pool, &store, target, credential, firmware, server)
        .await
        .map_err(|_| BenchError("AP and standard registration"))?;
    let queue = admission.queue();
    let worker = Worker::with_production_executor(pool.clone(), Arc::clone(queue), store);
    let job_id = worker
        .admit_safe_plan(
            pool,
            "1",
            &Plan {
                key: PlanKey {
                    device_id: 1,
                    field: "ntp".into(),
                    revision: 1,
                },
                expected: json!(server),
                assignment_id: 1,
            },
            clock().utc_ms,
        )
        .await
        .map_err(|_| BenchError("scheduler admission"))?;
    let outbound_write_requests = BENCH_WRITE_REQUESTS
        .scope(Cell::new(0), async {
            worker.run_once(pool, queue).await?;
            Ok::<_, crate::config_jobs::worker::Error>(BENCH_WRITE_REQUESTS.with(Cell::get))
        })
        .await
        .map_err(|_| BenchError("production worker tick"))?;
    let after = read().await.map_err(|_| BenchError("final NTP read"))?;
    let transitions = sqlx::query_as(
        "SELECT from_state, to_state, detail FROM config_stage_events WHERE job_id = ? ORDER BY id",
    )
    .bind(job_id)
    .fetch_all(pool)
    .await
    .map_err(|_| BenchError("stage event read"))?;
    let state = sqlx::query_scalar("SELECT state FROM config_job_stages WHERE job_id = ?")
        .bind(job_id)
        .fetch_one(pool)
        .await
        .map_err(|_| BenchError("stage state read"))?;
    Ok(Report {
        job_id,
        transitions,
        state,
        outbound_write_requests,
        before,
        after,
    })
}

async fn seed(
    pool: &SqlitePool,
    store: &SecretStore,
    target: &Target<'_>,
    credential: &Credential<'_>,
    firmware: &str,
    server: &str,
) -> Result<(), Box<dyn std::error::Error>> {
    let key = store.setup(false).await?;
    store.verify(&key, &Admin::for_device_bench()?).await?;
    let secret = zeroize::Zeroizing::new(serde_json::to_vec(credential)?);
    let version = store.stage_secret("bench-ap", &secret).await?;
    store.verify_secret("bench-ap", version).await?;
    sqlx::query("INSERT INTO sites (id, name) VALUES (1, 'Device bench')")
        .execute(pool)
        .await?;
    sqlx::query(
        "INSERT INTO devices (id, ip, site_id, vendor, model, role, secret_id, secret_version,
                             verified_serial, firmware_version, pinned_fingerprint,
                             observed_at, measured_status, last_seen_at)
         VALUES (1, ?, 1, 'tachyon', ?, 'ap', 'bench-ap', ?, ?, ?, ?, ?, 'online', ?)",
    )
    .bind(target.address.ip().to_canonical().to_string())
    .bind(&target.expected.model)
    .bind(version)
    .bind(&target.expected.verified_serial)
    .bind(firmware)
    .bind(target.approved_pin.as_ref().map(<[u8; 32]>::as_slice))
    .bind(clock().utc_ms)
    .bind(clock().utc_ms)
    .execute(pool)
    .await?;
    sqlx::query(
        "INSERT INTO standard_assignments
        (id, scope_level, scope_id, field, value_json, revision, actor)
        VALUES (1, 'global', 'all', 'ntp', ?, 1, 'device-bench')",
    )
    .bind(serde_json::to_string(server)?)
    .execute(pool)
    .await?;
    let hour = jiff::tz::TimeZone::UTC
        .to_datetime(jiff::Timestamp::now())
        .hour();
    sqlx::query(
        "INSERT INTO settings (key, value) VALUES
        ('schedule_enabled','true'), ('schedule_days','mon,tue,wed,thu,fri,sat,sun'),
        ('schedule_start_hour',?), ('schedule_end_hour',?), ('timezone','UTC'),
        ('firmware_window_ramp_minutes','[120]')",
    )
    .bind(hour.to_string())
    .bind(((hour + 3) % 24).to_string())
    .execute(pool)
    .await?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::future::ready;

    use super::*;
    use crate::read_contract::{ExpectedIdentity, Role};

    async fn fake_device(after: &str) -> Result<Report, BenchError> {
        let expected = ExpectedIdentity {
            model: "TNA-301".into(),
            role: Role::Ap,
            verified_serial: Some("fixture-ap".into()),
        };
        let target = Target {
            address: ([192, 0, 2, 1], 443).into(),
            approved_pin: Some([1; 32]),
            expected: &expected,
            deadline: Instant::now(),
        };
        let credential = Credential {
            username: "fixture",
            password: "fixture",
        };
        let mut results = ["before.example", after].into_iter();
        run_with(
            &target,
            &credential,
            "fixture-firmware",
            "desired.example",
            || {
                ready(
                    results
                        .next()
                        .map(|server| json!({"servers": [server]}))
                        .ok_or(ReadError::InvalidResponse),
                )
            },
        )
        .await
    }

    #[tokio::test]
    async fn passes_when_the_production_worker_holds_and_ntp_is_unchanged() -> Result<(), BenchError>
    {
        let report = fake_device("before.example").await?;
        assert_eq!(report.outbound_write_requests, 0);
        assert!(report.passed());
        Ok(())
    }

    #[tokio::test]
    async fn fails_when_the_fake_device_reports_changed_ntp() -> Result<(), BenchError> {
        let report = fake_device("changed.example").await?;
        assert_eq!(report.state, "held");
        assert_eq!(report.outbound_write_requests, 0);
        assert!(!report.passed());
        Ok(())
    }
}
