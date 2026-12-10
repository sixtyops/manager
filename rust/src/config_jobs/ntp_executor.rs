use std::{sync::Arc, time::Duration};

use serde::Deserialize;
use sqlx::SqlitePool;
use tokio::time::Instant;
use zeroize::Zeroizing;

use crate::{
    admission::{ClaimWriter, clock},
    config_jobs::runner::{BoxFut, ReconcileOutcome, StageExecutor, WriteOutcome},
    queue::{DispatchFence, Lease, Queue},
    read_contract::{Credential, ExpectedIdentity, Role, Target},
    recovery::SecretStore,
};

pub(crate) struct NtpExecutor {
    pool: SqlitePool,
    queue: Arc<Queue<ClaimWriter>>,
    store: SecretStore,
    transport: Arc<dyn NtpTransport>,
    clock: fn() -> crate::queue::ClockReading,
}

trait NtpTransport: Send + Sync {
    fn apply<'a>(
        &'a self,
        request: NtpRequest<'a>,
    ) -> BoxFut<'a, Result<bool, crate::queue::QueueError>>;
}

struct NtpRequest<'a> {
    queue: &'a Queue<ClaimWriter>,
    store: &'a SecretStore,
    lease: &'a Lease,
    target_id: i64,
    fence: &'a DispatchFence<'a>,
    target: &'a Target<'a>,
    credential: &'a Credential<'a>,
    firmware: &'a str,
    server: &'a str,
}

struct QueueNtpTransport;

impl NtpTransport for QueueNtpTransport {
    fn apply<'a>(
        &'a self,
        request: NtpRequest<'a>,
    ) -> BoxFut<'a, Result<bool, crate::queue::QueueError>> {
        Box::pin(async move {
            request
                .queue
                .execute_tachyon_ntp(
                    request.store,
                    request.lease,
                    request.target_id,
                    request.fence,
                    request.target,
                    request.credential,
                    request.firmware,
                    request.server,
                    clock,
                )
                .await
        })
    }
}

#[derive(sqlx::FromRow)]
struct Device {
    ip: String,
    model: String,
    verified_serial: Option<String>,
    firmware_version: Option<String>,
    pinned_fingerprint: Option<Vec<u8>>,
    secret_id: String,
    secret_version: i64,
}

#[derive(Deserialize)]
struct DeviceCredential {
    username: Zeroizing<String>,
    password: Zeroizing<String>,
}

impl NtpExecutor {
    pub(crate) fn new(
        pool: SqlitePool,
        queue: Arc<Queue<ClaimWriter>>,
        store: SecretStore,
    ) -> Self {
        Self {
            pool,
            queue,
            store,
            transport: Arc::new(QueueNtpTransport),
            clock,
        }
    }

    #[cfg(test)]
    fn with_transport(
        pool: SqlitePool,
        queue: Arc<Queue<ClaimWriter>>,
        store: SecretStore,
        transport: Arc<dyn NtpTransport>,
        clock: fn() -> crate::queue::ClockReading,
    ) -> Self {
        Self {
            pool,
            queue,
            store,
            transport,
            clock,
        }
    }

    #[expect(
        clippy::too_many_lines,
        reason = "Keep preflight, credential resolution, and write attempt ordering explicit"
    )]
    async fn apply_ntp(
        &self,
        job_id: i64,
        targets: &[i64],
        lease: &Lease,
        fence: &DispatchFence<'_>,
    ) -> Option<WriteOutcome> {
        let [target_id] = targets else {
            return None;
        };
        if self
            .queue
            .validate_dispatch_context(lease, *target_id, fence, self.clock)
            .await
            .is_err()
        {
            return None;
        }
        let intent: String = sqlx::query_scalar(
            "SELECT intent_json FROM config_job_admission WHERE job_id = ? AND actor = 'scheduler'",
        )
        .bind(job_id)
        .fetch_optional(&self.pool)
        .await
        .ok()??;
        let (intent_device, field, _revision, server, _assignment_id): (
            i64,
            String,
            i64,
            serde_json::Value,
            i64,
        ) = serde_json::from_str(&intent).ok()?;
        if intent_device != *target_id || field != "ntp" {
            return None;
        }
        let server = server.as_str()?;
        let device: Device = sqlx::query_as(
            "SELECT ip, model, verified_serial, firmware_version, pinned_fingerprint,
                    secret_id, secret_version
             FROM devices WHERE id = ? AND vendor = 'tachyon' COLLATE NOCASE AND role = 'ap'",
        )
        .bind(target_id)
        .fetch_optional(&self.pool)
        .await
        .ok()??;
        let firmware = device.firmware_version.as_deref()?;
        let now = (self.clock)();
        let observed_at = jiff::Timestamp::from_millisecond(now.utc_ms).ok()?;
        let mut conn = self.pool.acquire().await.ok()?;
        if crate::config_preview::approval::check_permit(
            &self.store,
            &mut conn,
            job_id,
            *target_id,
            observed_at,
            Some((firmware, server)),
        )
        .await
        .is_err()
        {
            return None;
        }
        drop(conn);
        let address = std::net::SocketAddr::new(device.ip.parse().ok()?, 443);
        let pin: [u8; 32] = device.pinned_fingerprint?.try_into().ok()?;
        let bytes = self
            .store
            .secret_for_poll(&device.secret_id, device.secret_version, false)
            .await
            .ok()?;
        let credential: DeviceCredential = serde_json::from_slice(&bytes).ok()?;
        let expected = ExpectedIdentity {
            model: device.model,
            role: Role::Ap,
            verified_serial: device.verified_serial,
        };
        let target = Target {
            address,
            approved_pin: Some(pin),
            expected: &expected,
            deadline: Instant::now() + Duration::from_secs(30),
        };
        let device_credential = Credential {
            username: &credential.username,
            password: &credential.password,
        };
        let result = self
            .transport
            .apply(NtpRequest {
                queue: &self.queue,
                store: &self.store,
                lease,
                target_id: *target_id,
                fence,
                target: &target,
                credential: &device_credential,
                firmware,
                server,
            })
            .await;
        let attempt_sql = if matches!(result, Ok(true)) {
            "SELECT id FROM config_write_attempts WHERE job_id = ? AND target_id = ? ORDER BY id DESC LIMIT 1"
        } else {
            "SELECT id FROM config_write_attempts WHERE job_id = ? AND target_id = ? AND outcome IS NULL ORDER BY id DESC LIMIT 1"
        };
        let attempt_id: Option<i64> = sqlx::query_scalar(attempt_sql)
            .bind(job_id)
            .bind(target_id)
            .fetch_optional(&self.pool)
            .await
            .ok()?;
        let attempt_id = attempt_id?;
        Some(match result {
            Ok(true) => WriteOutcome::Verified { attempt_id },
            Ok(false) | Err(_) => WriteOutcome::Uncertain { attempt_id },
        })
    }
}

impl StageExecutor for NtpExecutor {
    fn outstanding_apply_attempt(&self, job_id: i64) -> BoxFut<'_, Option<i64>> {
        Box::pin(async move {
            sqlx::query_scalar(
                "SELECT id FROM config_write_attempts WHERE job_id = ? AND outcome IS NULL
                 ORDER BY id DESC LIMIT 1",
            )
            .bind(job_id)
            .fetch_optional(&self.pool)
            .await
            .ok()
            .flatten()
        })
    }

    fn outstanding_rollback_attempt(&self, _job_id: i64) -> BoxFut<'_, Option<i64>> {
        Box::pin(async { None })
    }

    fn apply(&self, _job_id: i64, _targets: &[i64]) -> BoxFut<'_, Option<WriteOutcome>> {
        Box::pin(async { None })
    }

    fn apply_authorized<'a>(
        &'a self,
        job_id: i64,
        targets: &'a [i64],
        lease: &'a Lease,
        fence: &'a DispatchFence<'_>,
    ) -> BoxFut<'a, Option<WriteOutcome>> {
        Box::pin(self.apply_ntp(job_id, targets, lease, fence))
    }

    fn rollback(
        &self,
        _job_id: i64,
        _targets: &[i64],
        _snapshot_ref: Option<&str>,
    ) -> BoxFut<'_, Option<WriteOutcome>> {
        Box::pin(async { None })
    }

    fn reconcile(&self, _job_id: i64, attempt_id: i64) -> BoxFut<'_, ReconcileOutcome> {
        Box::pin(async move { ReconcileOutcome::StillUnknown { attempt_id } })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        bootstrap::storage::MIGRATIONS,
        queue::{ClockReading, LeaseRequest, ScheduledClaim, windows::WindowSettings},
    };
    use sha2::{Digest, Sha256};
    use sqlx::sqlite::SqlitePoolOptions;
    use std::sync::atomic::{AtomicUsize, Ordering};

    const SERVER: &str = "192.0.2.10";

    fn fixed_clock() -> ClockReading {
        ClockReading {
            utc_ms: 0,
            monotonic: std::time::Instant::now(),
        }
    }

    #[derive(Clone, Default)]
    struct FakeTransport(Arc<AtomicUsize>);

    impl NtpTransport for FakeTransport {
        fn apply<'a>(
            &'a self,
            _request: NtpRequest<'a>,
        ) -> BoxFut<'a, Result<bool, crate::queue::QueueError>> {
            self.0.fetch_add(1, Ordering::SeqCst);
            Box::pin(async { Err(crate::queue::QueueError::TransitionRejected) })
        }
    }

    struct Fixture {
        _directory: tempfile::TempDir,
        pool: SqlitePool,
        store: SecretStore,
        queue: Arc<Queue<ClaimWriter>>,
        lease: Lease,
        digest: Vec<u8>,
        now: ClockReading,
    }

    impl Fixture {
        fn fence(&self, ap_id: i64) -> DispatchFence<'_> {
            DispatchFence {
                ap_id,
                intent_digest: &self.digest,
                restore_epoch: 0,
            }
        }
    }

    #[expect(
        clippy::too_many_lines,
        reason = "Build a persistent Manager fixture with a valid scheduler lease and secret store"
    )]
    async fn fixture(intent_server: &str) -> Fixture {
        let directory = tempfile::tempdir().unwrap();
        let database_path = directory.path().join("manager.db");
        let options = sqlx::sqlite::SqliteConnectOptions::new()
            .filename(&database_path)
            .create_if_missing(true);
        let pool = SqlitePoolOptions::new()
            .max_connections(2)
            .connect_with(options)
            .await
            .unwrap();
        MIGRATIONS.run(&pool).await.unwrap();
        let mut backup_dir = directory.path().to_owned();
        backup_dir.push("backups");
        let store = SecretStore::open(pool.clone(), directory.path().join("keys"), backup_dir)
            .await
            .unwrap();
        let recovery_key = store.setup(false).await.unwrap();
        store
            .verify(&recovery_key, &crate::auth::Admin::for_test())
            .await
            .unwrap();
        let secret = serde_json::to_vec(&serde_json::json!({
            "username": "fixture-user",
            "password": "fixture-password",
        }))
        .unwrap();
        let secret_version = store.stage_secret("fixture", &secret).await.unwrap();
        store
            .verify_secret("fixture", secret_version)
            .await
            .unwrap();
        sqlx::raw_sql(
            "INSERT INTO sites (id, name) VALUES (1, 'test');
             INSERT INTO settings (key, value) VALUES
                ('schedule_enabled', 'true'), ('schedule_days', 'mon,tue,wed,thu,fri,sat,sun'),
                ('schedule_start_hour', '0'), ('schedule_end_hour', '23'),
                ('timezone', 'UTC'), ('firmware_window_ramp_minutes', '[120]');
             INSERT INTO devices (id, ip, site_id, vendor, model, role, secret_id, secret_version,
                                  verified_serial, firmware_version, pinned_fingerprint,
                                  observed_at, measured_status, last_seen_at)
             VALUES (7, '192.0.2.7', 1, 'tachyon', 'TNA-301', 'ap', 'fixture', 1,
                     'fixture-serial', '1.2.3', zeroblob(32), 0, 'online', 0);
             INSERT INTO standard_assignments
                (id, scope_level, scope_id, field, value_json, revision, actor)
             VALUES (3, 'global', 'all', 'ntp', '\"192.0.2.10\"', 4, 'operator');",
        )
        .execute(&pool)
        .await
        .unwrap();
        let intent_json = serde_json::json!((7, "ntp", 4, intent_server, 3)).to_string();
        let digest = Sha256::digest(intent_json.as_bytes()).to_vec();
        sqlx::query(
            "INSERT INTO queue_jobs (id, operation_key, site_id, state, created_at, updated_at)
             VALUES (1, '7:ntp:4', '1', 'queued', 0, 0)",
        )
        .execute(&pool)
        .await
        .unwrap();
        sqlx::query(
            "INSERT INTO config_job_admission
             (job_id, actor_id, actor, request_id, key_digest, intent_digest, intent_json,
              target_ids, claim_window_ordinal)
             VALUES (1, 0, 'scheduler', '7:ntp:4', zeroblob(32), ?, ?, '[7]', 1)",
        )
        .bind(&digest)
        .bind(&intent_json)
        .execute(&pool)
        .await
        .unwrap();
        crate::config_jobs::stages::create(&pool, 1, "[7]", None)
            .await
            .unwrap();
        let now = ClockReading {
            utc_ms: 0,
            monotonic: std::time::Instant::now(),
        };
        let queue = Arc::new(Queue::new(pool.clone(), ClaimWriter, || now).await.unwrap());
        let request = LeaseRequest::new("ntp-test", now, 60_000).unwrap();
        let settings = WindowSettings {
            enabled: true,
            zone: crate::queue::windows::ScheduleZone::Named(jiff::tz::TimeZone::UTC),
            days: &[
                jiff::civil::Weekday::Monday,
                jiff::civil::Weekday::Tuesday,
                jiff::civil::Weekday::Wednesday,
                jiff::civil::Weekday::Thursday,
                jiff::civil::Weekday::Friday,
                jiff::civil::Weekday::Saturday,
                jiff::civil::Weekday::Sunday,
            ],
            start_hour: 0,
            end_hour: 23,
            ramp_minutes: &[120],
            ordinal: std::num::NonZeroUsize::MIN,
            stored_cutoff: None,
        };
        let ScheduledClaim::Ready { lease, .. } = queue
            .claim_scheduled("1", 1, &request, || now, &settings)
            .await
            .unwrap()
        else {
            panic!("The scheduled claim should be ready")
        };
        Fixture {
            _directory: directory,
            pool,
            store,
            queue,
            lease,
            digest,
            now,
        }
    }

    async fn dispatch(fixture: &Fixture, fence: &DispatchFence<'_>, transport: FakeTransport) {
        let executor = NtpExecutor::with_transport(
            fixture.pool.clone(),
            Arc::clone(&fixture.queue),
            fixture.store.clone(),
            Arc::new(transport),
            fixed_clock,
        );
        let _ = executor.apply_ntp(1, &[7], &fixture.lease, fence).await;
    }

    #[tokio::test]
    async fn matching_intent_reaches_the_fake_transport() {
        let fixture = fixture(SERVER).await;
        let fence = fixture.fence(7);
        fixture
            .queue
            .validate_dispatch_context(&fixture.lease, 7, &fence, || fixture.now)
            .await
            .unwrap();
        let mut conn = fixture.pool.acquire().await.unwrap();
        crate::config_preview::approval::check_permit(
            &fixture.store,
            &mut conn,
            1,
            7,
            jiff::Timestamp::UNIX_EPOCH,
            Some(("1.2.3", SERVER)),
        )
        .await
        .unwrap();
        drop(conn);
        let secret = fixture
            .store
            .secret_for_device("fixture", None)
            .await
            .unwrap();
        let _: DeviceCredential = serde_json::from_slice(&secret).unwrap();
        let transport = FakeTransport::default();
        dispatch(&fixture, &fence, transport.clone()).await;
        assert_eq!(transport.0.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn mismatched_intent_stops_before_the_fake_transport() {
        let fixture = fixture("192.0.2.11").await;
        let transport = FakeTransport::default();
        dispatch(&fixture, &fixture.fence(7), transport.clone()).await;
        assert_eq!(transport.0.load(Ordering::SeqCst), 0);
    }

    #[tokio::test]
    async fn stale_standard_revision_stops_before_the_fake_transport() {
        let fixture = fixture(SERVER).await;
        sqlx::query("UPDATE standard_assignments SET revision = 5 WHERE id = 3")
            .execute(&fixture.pool)
            .await
            .unwrap();
        let transport = FakeTransport::default();
        dispatch(&fixture, &fixture.fence(7), transport.clone()).await;
        assert_eq!(transport.0.load(Ordering::SeqCst), 0);
    }

    #[tokio::test]
    async fn stale_lease_stops_before_the_fake_transport() {
        let fixture = fixture(SERVER).await;
        sqlx::query("UPDATE queue_site_leases SET generation = generation + 1 WHERE site_id = '1'")
            .execute(&fixture.pool)
            .await
            .unwrap();
        let transport = FakeTransport::default();
        dispatch(&fixture, &fixture.fence(7), transport.clone()).await;
        assert_eq!(transport.0.load(Ordering::SeqCst), 0);
    }

    #[tokio::test]
    async fn mismatched_fence_stops_before_the_fake_transport() {
        let fixture = fixture(SERVER).await;
        let transport = FakeTransport::default();
        dispatch(&fixture, &fixture.fence(8), transport.clone()).await;
        assert_eq!(transport.0.load(Ordering::SeqCst), 0);
    }

    #[tokio::test]
    async fn recovery_uses_the_persisted_attempt_id() {
        let fixture = fixture(SERVER).await;
        sqlx::query(
            "INSERT INTO audit_events (id, actor, request_id, action)
             VALUES (91, 'scheduler', '7:ntp:4', 'config_write')",
        )
        .execute(&fixture.pool)
        .await
        .unwrap();
        sqlx::query(
            "INSERT INTO config_write_attempts (id, job_id, target_id, ap_id, intent_digest, started_at)
             VALUES (91, 1, 7, 7, ?, 0)",
        )
        .bind(&fixture.digest)
        .execute(&fixture.pool)
        .await
        .unwrap();
        let executor = NtpExecutor::with_transport(
            fixture.pool.clone(),
            Arc::clone(&fixture.queue),
            fixture.store.clone(),
            Arc::new(FakeTransport::default()),
            fixed_clock,
        );

        let attempt_id = executor.outstanding_apply_attempt(1).await.unwrap();
        assert_eq!(attempt_id, 91);
        assert_eq!(
            executor.reconcile(1, attempt_id).await,
            ReconcileOutcome::StillUnknown { attempt_id: 91 }
        );
    }
}
