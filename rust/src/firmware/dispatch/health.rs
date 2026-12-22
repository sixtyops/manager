//! Post-update health contract for roles that carry other devices' traffic.
//!
//! A switch, or a router with a port telemetry provider, succeeds only when
//! all three checks pass after the target version is verified:
//!
//! 1. Every physical port with link before the write has link again.
//! 2. Each of those ports shows RX and TX byte growth across two fresh reads.
//! 3. Every frozen same-site device that was healthy before the write answers
//!    a fresh pinned, serial-checked read.
//!
//! The baseline is captured after the site lease and before any write. A
//! missing baseline holds the attempt in `eligible`, so staging cannot start.
//! Each check shares one recovery window that starts after verification.

use std::{
    collections::{BTreeMap, BTreeSet},
    future::Future,
    net::SocketAddr,
    time::Duration,
};

use futures_util::future::join_all;
use tokio::time::{Instant, sleep, sleep_until, timeout_at};

use crate::read_contract::{
    ExpectedIdentity, Fingerprint, PortSample, ReadError, ReadOutcome, Role,
};

use super::{
    Attempt, Context, Device, DeviceSecret, Dispatch, Store,
    activate::{HealthHold, hold_with_detail},
};
use crate::firmware::{attempt::AttemptError, eligibility::has_attempt_driver};

pub(super) type Ports = BTreeMap<String, PortSample>;

/// Each read of the switch or a downstream device must finish in this time.
const READ_TIMEOUT: Duration = Duration::from_secs(10);
/// Read at most this many downstream devices at once.
const DOWNSTREAM_READS: usize = 16;

/// Bounds for the post-update checks.
#[derive(Clone, Copy, Debug)]
pub(super) struct Timing {
    /// The whole recovery window for ports, traffic and downstream devices.
    pub(super) window: Duration,
    /// The gap between the two counter reads of one traffic pair.
    pub(super) traffic: Duration,
    /// The pause before the next read after a failed check.
    pub(super) retry: Duration,
}

impl Timing {
    /// About three minutes of `PoE` boot plus one failed poll interval.
    /// Calibrate from the bench; this is not an operator setting.
    pub(super) const PRODUCTION: Self = Self {
        window: Duration::from_mins(5),
        traffic: Duration::from_secs(30),
        retry: Duration::from_secs(5),
    };
}

/// The hold outcome for each failed check. The names cover the switch and
/// router roles.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Failure {
    Baseline,
    PortLink,
    Traffic,
    Downstream,
}

impl Failure {
    pub(super) const fn outcome(self) -> &'static str {
        match self {
            Self::Baseline => "switch_baseline_unavailable",
            Self::PortLink => "switch_port_link_failed",
            Self::Traffic => "switch_traffic_failed",
            Self::Downstream => "switch_downstream_health_failed",
        }
    }

    fn hold(self, detail: serde_json::Value) -> HealthHold {
        HealthHold {
            outcome: self.outcome(),
            detail,
        }
    }
}

/// The vendor reader for port link and counters.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Provider {
    Tachyon,
}

fn provider(vendor: &str, role: Role) -> Option<Provider> {
    match (vendor, role) {
        ("tachyon", Role::Switch) => Some(Provider::Tachyon),
        _ => None,
    }
}

/// A switch always needs the checks and fails closed without a provider. A
/// router needs them when its hardware has a port telemetry provider.
pub(super) fn applies(vendor: &str, role: Role) -> bool {
    role == Role::Switch || (role == Role::Router && provider(vendor, role).is_some())
}

/// One same-site device frozen before the write.
pub(super) struct Downstream {
    id: i64,
    site_id: i64,
    context: Context,
}

/// The pre-write evidence for one attempt.
pub(super) struct Baseline {
    ports_up: BTreeSet<String>,
    downstream: Vec<Downstream>,
}

/// Freeze every same-site non-switch device that is online, verified, has no
/// error and no pending pin. A frozen device that Manager cannot read with a
/// pinned TLS session fails the baseline.
pub(super) async fn freeze_downstream(
    store: &Store,
    device_id: i64,
    switch: &Context,
) -> Result<Vec<Downstream>, ()> {
    if !applies(&switch.vendor, switch.expected.role) {
        return Ok(Vec::new());
    }
    let rows = frozen_ids(&store.database, device_id)
        .await
        .map_err(|_| ())?;
    let mut frozen = Vec::with_capacity(rows.len());
    for (id, site_id) in rows {
        let context = downstream_context(store, id).await.ok_or(())?;
        frozen.push(Downstream {
            id,
            site_id,
            context,
        });
    }
    Ok(frozen)
}

/// Same-site non-switch devices that are healthy now, with their site.
async fn frozen_ids(database: &sqlx::SqlitePool, device_id: i64) -> sqlx::Result<Vec<(i64, i64)>> {
    sqlx::query_as(
        "SELECT d.id, d.site_id FROM devices d
         JOIN inventory_device_state s ON s.id=d.id
         JOIN devices sw ON sw.id=?1 AND sw.site_id=d.site_id
         WHERE d.id<>?1 AND d.role<>'switch' AND s.status='online'
           AND d.verified_serial IS NOT NULL AND d.verified_serial<>''
           AND d.last_error IS NULL AND d.pending_fingerprint IS NULL
         ORDER BY d.id",
    )
    .bind(device_id)
    .fetch_all(database)
    .await
}

async fn downstream_context(store: &Store, id: i64) -> Option<Context> {
    let device = sqlx::query_as::<_, Device>(
        "SELECT ip, lower(vendor) AS vendor, model, role, verified_serial, pinned_fingerprint,
                secret_id, secret_version
         FROM devices WHERE id=? AND pin_transport='tls'",
    )
    .bind(id)
    .fetch_optional(&store.database)
    .await
    .ok()??;
    if !has_attempt_driver(&device.vendor) {
        return None;
    }
    let role = Role::ALL
        .into_iter()
        .find(|role| role.key() == device.role)?;
    let pin: Fingerprint = device.pinned_fingerprint.as_deref()?.try_into().ok()?;
    let payload = store
        .recovery
        .secret_for_poll(&device.secret_id, device.secret_version, false)
        .await
        .ok()?;
    let secret: DeviceSecret = serde_json::from_slice(&payload).ok()?;
    Some(Context {
        address: SocketAddr::new(device.ip.parse().ok()?, 443),
        vendor: device.vendor,
        pin,
        expected: ExpectedIdentity {
            model: device.model,
            role,
            verified_serial: device.verified_serial,
        },
        secret,
        secret_id: device.secret_id,
        secret_version: device.secret_version,
    })
}

/// Physical ports with link in one read.
fn linked(ports: &Ports) -> BTreeSet<String> {
    ports
        .iter()
        .filter(|(_, port)| port.link)
        .map(|(name, _)| name.clone())
        .collect()
}

/// Formerly-up ports that are missing or have no link in this read.
fn missing_links(up: &BTreeSet<String>, ports: &Ports) -> Vec<String> {
    up.iter()
        .filter(|name| !ports.get(*name).is_some_and(|port| port.link))
        .cloned()
        .collect()
}

/// Formerly-up ports without strict RX and TX growth from `first` to
/// `second`. A decrease is a counter reset or wrap and never counts as
/// traffic.
fn idle_ports(up: &BTreeSet<String>, first: &Ports, second: &Ports) -> Vec<String> {
    up.iter()
        .filter(|name| match (first.get(*name), second.get(*name)) {
            (Some(a), Some(b)) => !(b.rx_bytes > a.rx_bytes && b.tx_bytes > a.tx_bytes),
            _ => true,
        })
        .cloned()
        .collect()
}

/// Run the three checks inside one recovery window.
///
/// `read_ports` takes one fresh port read. `recovered` takes one fresh read
/// of one frozen device. Port reads retry until each formerly-up port has
/// link and two reads one traffic interval apart show RX and TX growth on
/// each. Downstream reads retry until every frozen device answers.
pub(super) async fn verify<'a, P, PF, R, RF>(
    baseline: &'a Baseline,
    timing: Timing,
    mut read_ports: P,
    recovered: R,
) -> Result<(), HealthHold>
where
    P: FnMut() -> PF,
    PF: Future<Output = Result<Ports, ReadError>>,
    R: Fn(&'a Downstream) -> RF,
    RF: Future<Output = bool>,
{
    let deadline = Instant::now() + timing.window;
    let mut last = Failure::PortLink.hold(serde_json::json!({"reason":"unreadable"}));
    loop {
        if Instant::now() >= deadline {
            return Err(last);
        }
        match read_ports().await {
            Err(_) => {
                last = Failure::PortLink.hold(serde_json::json!({"reason":"unreadable"}));
            }
            Ok(first) => {
                let missing = missing_links(&baseline.ports_up, &first);
                if missing.is_empty() {
                    sleep(timing.traffic).await;
                    match read_ports().await {
                        Err(_) => {
                            last =
                                Failure::Traffic.hold(serde_json::json!({"reason":"unreadable"}));
                        }
                        Ok(second) => {
                            let missing = missing_links(&baseline.ports_up, &second);
                            let idle = idle_ports(&baseline.ports_up, &first, &second);
                            if missing.is_empty() && idle.is_empty() {
                                if Instant::now() >= deadline {
                                    return Err(Failure::Traffic
                                        .hold(serde_json::json!({"reason":"deadline"})));
                                }
                                break;
                            }
                            last = if missing.is_empty() {
                                Failure::Traffic.hold(serde_json::json!({"idle_ports": idle}))
                            } else {
                                Failure::PortLink.hold(serde_json::json!({"down_ports": missing}))
                            };
                        }
                    }
                } else {
                    last = Failure::PortLink.hold(serde_json::json!({"down_ports": missing}));
                }
            }
        }
        sleep(timing.retry).await;
    }
    let mut pending: Vec<&Downstream> = baseline.downstream.iter().collect();
    loop {
        let mut failed = Vec::new();
        let mut chunks = pending.chunks(DOWNSTREAM_READS);
        while let Some(chunk) = chunks.next() {
            let results = if Instant::now() < deadline {
                timeout_at(
                    deadline,
                    join_all(chunk.iter().map(|device| recovered(device))),
                )
                .await
                .ok()
                .filter(|_| Instant::now() < deadline)
            } else {
                None
            };
            let Some(results) = results else {
                failed.extend_from_slice(chunk);
                failed.extend(chunks.flatten().copied());
                break;
            };
            failed.extend(
                chunk
                    .iter()
                    .zip(results)
                    .filter_map(|(device, ok)| (!ok).then_some(*device)),
            );
        }
        pending = failed;
        if Instant::now() >= deadline {
            let mut ids: Vec<i64> = pending.iter().map(|device| device.id).collect();
            ids.sort_unstable();
            return Err(Failure::Downstream.hold(serde_json::json!({"device_ids": ids})));
        }
        if pending.is_empty() {
            return Ok(());
        }
        sleep_until(deadline.min(Instant::now() + timing.retry)).await;
    }
}

impl Dispatch {
    async fn read_ports_before_write(&self) -> Result<Ports, ReadError> {
        match provider(&self.context.vendor, self.context.expected.role) {
            Some(Provider::Tachyon) => {
                let (session, _) = self.context.connect_with_timeout(READ_TIMEOUT).await?;
                session.port_telemetry().await
            }
            None => Err(ReadError::IdentityMismatch),
        }
    }

    async fn read_ports_after_flash(&self, attempt: &Attempt) -> Result<Ports, ReadError> {
        match provider(&self.context.vendor, self.context.expected.role) {
            Some(Provider::Tachyon) => tokio::time::timeout(READ_TIMEOUT, async {
                let (session, _, _) = self.connect_after_flash(attempt).await?;
                session.port_telemetry().await
            })
            .await
            .map_err(|_| ReadError::Deadline)?,
            None => Err(ReadError::IdentityMismatch),
        }
    }

    /// Capture the pre-write baseline when the role needs health checks.
    /// Returns `false` after it holds the attempt with
    /// `switch_baseline_unavailable`; the attempt stays out of staging, so
    /// no write is sent.
    pub(super) async fn capture_health_baseline(
        &mut self,
        attempt: &mut Attempt,
        downstream: Result<Vec<Downstream>, ()>,
    ) -> Result<bool, AttemptError> {
        if !applies(&self.context.vendor, self.context.expected.role) {
            return Ok(true);
        }
        let ports = self.read_ports_before_write().await;
        let (ports, downstream) = match (ports, downstream) {
            (Ok(ports), Ok(downstream)) => (linked(&ports), downstream),
            (ports, downstream) => {
                let detail = serde_json::json!({
                    "ports_readable": ports.is_ok(),
                    "downstream_frozen": downstream.is_ok(),
                });
                hold_baseline(&self.database, attempt, &detail).await?;
                return Ok(false);
            }
        };
        if ports.is_empty() {
            let detail = serde_json::json!({"ports_up": []});
            hold_baseline(&self.database, attempt, &detail).await?;
            return Ok(false);
        }
        let detail = serde_json::json!({
            "ports_up": ports,
            "downstream_device_ids": downstream.iter().map(|device| device.id).collect::<Vec<_>>(),
        });
        sqlx::query(
            "INSERT INTO audit_events(actor,request_id,action,target,detail_json)
             VALUES ('system','firmware-attempt-' || ?1,'firmware.attempt.health_baseline',?1,?2)",
        )
        .bind(attempt.id)
        .bind(detail.to_string())
        .execute(&self.database)
        .await?;
        self.health = Some(Baseline {
            ports_up: ports,
            downstream,
        });
        Ok(true)
    }

    /// Run the post-update checks for a role that needs them.
    pub(super) async fn verify_post_update_health(
        &self,
        attempt: &Attempt,
    ) -> Result<(), HealthHold> {
        if !applies(&self.context.vendor, self.context.expected.role) {
            return Ok(());
        }
        let Some(baseline) = &self.health else {
            return Err(Failure::Baseline.hold(serde_json::json!({"ports_up": []})));
        };
        verify(
            baseline,
            self.health_timing,
            || self.read_ports_after_flash(attempt),
            |device| downstream_recovered(&self.database, device),
        )
        .await
    }
}

/// A frozen device recovers when it is still on the same site with the same
/// serial and a fresh pinned read verifies its model, role and serial.
async fn downstream_recovered(database: &sqlx::SqlitePool, device: &Downstream) -> bool {
    let expected = &device.context.expected;
    let current: bool = sqlx::query_scalar(
        "SELECT EXISTS(SELECT 1 FROM devices WHERE id=? AND site_id=? AND verified_serial=?)",
    )
    .bind(device.id)
    .bind(device.site_id)
    .bind(&expected.verified_serial)
    .fetch_one(database)
    .await
    .unwrap_or(false);
    if !current {
        return false;
    }
    let read = tokio::time::timeout(READ_TIMEOUT, device.context.read_vendor(READ_TIMEOUT)).await;
    matches!(
        read,
        Ok(Ok((ReadOutcome::Verified { identity, .. }, _)))
            if identity.role == expected.role
                && identity.model.eq_ignore_ascii_case(&expected.model)
                && expected.verified_serial.as_deref() == Some(identity.serial.as_str())
    )
}

async fn hold_baseline(
    database: &sqlx::SqlitePool,
    attempt: &mut Attempt,
    detail: &serde_json::Value,
) -> Result<(), AttemptError> {
    hold_with_detail(database, attempt, Failure::Baseline.outcome(), detail).await?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::sync::{
        Mutex,
        atomic::{AtomicUsize, Ordering},
    };

    use super::*;

    const ETHERNET: &[u8] =
        include_bytes!("../../../../tests/fixtures/tachyon/switch_ethernet.json");
    const SAMPLE1: &[u8] =
        include_bytes!("../../../../tests/fixtures/tachyon/switch_interfaces_sample1.json");
    const SAMPLE2: &[u8] =
        include_bytes!("../../../../tests/fixtures/tachyon/switch_interfaces_sample2.json");

    const FAST: Timing = Timing {
        window: Duration::from_millis(200),
        traffic: Duration::from_millis(5),
        retry: Duration::from_millis(5),
    };

    fn sample(body: &[u8]) -> Ports {
        crate::tachyon_reader::firmware::parse_port_telemetry(ETHERNET, body).unwrap()
    }

    fn context(id: i64) -> Context {
        Context {
            address: SocketAddr::from(([192, 0, 2, 10], 443)),
            vendor: "tachyon".into(),
            pin: [0; 32],
            expected: ExpectedIdentity {
                model: "TNA-301".into(),
                role: Role::Ap,
                verified_serial: Some(format!("serial-{id}")),
            },
            secret: DeviceSecret {
                username: zeroize::Zeroizing::new("admin".into()),
                password: zeroize::Zeroizing::new("fake".into()),
            },
            secret_id: String::new(),
            secret_version: 1,
        }
    }

    fn baseline(downstream: &[i64]) -> Baseline {
        Baseline {
            ports_up: linked(&sample(SAMPLE1)),
            downstream: downstream
                .iter()
                .map(|id| Downstream {
                    id: *id,
                    site_id: 1,
                    context: context(*id),
                })
                .collect(),
        }
    }

    /// Serve port reads in order; repeat the last read when the list ends.
    fn reads(reads: Vec<Ports>) -> impl FnMut() -> std::future::Ready<Result<Ports, ReadError>> {
        let reads = Mutex::new(reads.into_iter().collect::<std::collections::VecDeque<_>>());
        move || {
            let mut reads = reads.lock().unwrap();
            let read = if reads.len() > 1 {
                reads.pop_front()
            } else {
                reads.front().cloned()
            };
            std::future::ready(read.ok_or(ReadError::Transport))
        }
    }

    /// Serve port reads in a repeating cycle.
    fn cycle(reads: Vec<Ports>) -> impl FnMut() -> std::future::Ready<Result<Ports, ReadError>> {
        let mut next = reads.into_iter().cycle();
        move || std::future::ready(next.next().ok_or(ReadError::Transport))
    }

    fn all_recover(_: &Downstream) -> std::future::Ready<bool> {
        std::future::ready(true)
    }

    #[test]
    fn health_applies_to_switches_and_to_routers_with_a_provider() {
        assert!(applies("tachyon", Role::Switch));
        assert!(applies("cambium", Role::Switch), "a switch fails closed");
        assert!(!applies("mikrotik", Role::Router));
        assert!(!applies("tachyon", Role::Ap));
        assert!(!applies("tachyon", Role::Cpe));
        assert_eq!(provider("tachyon", Role::Switch), Some(Provider::Tachyon));
        assert_eq!(provider("cambium", Role::Switch), None);
    }

    #[tokio::test]
    async fn all_ports_live_with_traffic_and_recovered_devices_pass() {
        let result = verify(
            &baseline(&[2, 3]),
            FAST,
            reads(vec![sample(SAMPLE1), sample(SAMPLE2)]),
            all_recover,
        )
        .await;
        assert!(result.is_ok());
    }

    #[tokio::test]
    async fn formerly_up_port_without_link_holds() {
        let mut down = sample(SAMPLE2);
        down.get_mut("eth2").unwrap().link = false;
        let result = verify(
            &baseline(&[]),
            FAST,
            reads(vec![sample(SAMPLE1), down]),
            all_recover,
        )
        .await;
        let hold = result.unwrap_err();
        assert_eq!(hold.outcome, "switch_port_link_failed");
        assert_eq!(hold.detail["down_ports"], serde_json::json!(["eth2"]));
    }

    #[tokio::test]
    async fn port_down_in_every_read_holds() {
        let mut down = sample(SAMPLE1);
        down.get_mut("eth0").unwrap().link = false;
        let hold = verify(&baseline(&[]), FAST, reads(vec![down]), all_recover)
            .await
            .unwrap_err();
        assert_eq!(hold.outcome, "switch_port_link_failed");
        assert_eq!(hold.detail["down_ports"], serde_json::json!(["eth0"]));
    }

    #[tokio::test]
    async fn zero_rx_or_zero_tx_growth_holds() {
        for (rx, tx) in [(false, true), (true, false), (false, false)] {
            let first = sample(SAMPLE1);
            let mut second = sample(SAMPLE2);
            let port = second.get_mut("eth1").unwrap();
            if !rx {
                port.rx_bytes = first["eth1"].rx_bytes;
            }
            if !tx {
                port.tx_bytes = first["eth1"].tx_bytes;
            }
            let hold = verify(
                &baseline(&[]),
                FAST,
                cycle(vec![first, second]),
                all_recover,
            )
            .await
            .unwrap_err();
            assert_eq!(hold.outcome, "switch_traffic_failed", "rx {rx} tx {tx}");
            assert_eq!(hold.detail["idle_ports"], serde_json::json!(["eth1"]));
        }
    }

    #[tokio::test]
    async fn counter_reset_is_not_traffic() {
        let hold = verify(
            &baseline(&[]),
            FAST,
            reads(vec![sample(SAMPLE2), sample(SAMPLE1), sample(SAMPLE1)]),
            all_recover,
        )
        .await
        .unwrap_err();
        assert_eq!(hold.outcome, "switch_traffic_failed");
    }

    #[tokio::test]
    async fn idle_pair_retries_until_traffic_flows() {
        let result = verify(
            &baseline(&[]),
            FAST,
            reads(vec![
                sample(SAMPLE1),
                sample(SAMPLE1),
                sample(SAMPLE1),
                sample(SAMPLE2),
            ]),
            all_recover,
        )
        .await;
        assert!(result.is_ok());
    }

    #[tokio::test]
    async fn unreadable_ports_hold() {
        let hold = verify(
            &baseline(&[]),
            FAST,
            || std::future::ready(Err(ReadError::Transport)),
            all_recover,
        )
        .await
        .unwrap_err();
        assert_eq!(hold.outcome, "switch_port_link_failed");
    }

    #[tokio::test]
    async fn downstream_device_that_never_recovers_holds() {
        let hold = verify(
            &baseline(&[2, 3, 4]),
            FAST,
            reads(vec![sample(SAMPLE1), sample(SAMPLE2)]),
            |device: &Downstream| std::future::ready(device.id != 3),
        )
        .await
        .unwrap_err();
        assert_eq!(hold.outcome, "switch_downstream_health_failed");
        assert_eq!(hold.detail["device_ids"], serde_json::json!([3]));
    }

    #[tokio::test]
    async fn downstream_device_that_recovers_late_passes_and_is_reread() {
        let calls = AtomicUsize::new(0);
        let result = verify(
            &baseline(&[2]),
            FAST,
            reads(vec![sample(SAMPLE1), sample(SAMPLE2)]),
            |_: &Downstream| std::future::ready(calls.fetch_add(1, Ordering::Relaxed) >= 2),
        )
        .await;
        assert!(result.is_ok());
        assert_eq!(calls.load(Ordering::Relaxed), 3);
    }

    #[tokio::test]
    async fn downstream_pass_stops_at_deadline_and_holds_unverified_devices() {
        let ids: Vec<i64> = (1..=33).collect();
        let calls = AtomicUsize::new(0);
        let hold = verify(
            &baseline(&ids),
            FAST,
            reads(vec![sample(SAMPLE1), sample(SAMPLE2)]),
            |device: &Downstream| {
                calls.fetch_add(1, Ordering::Relaxed);
                let id = device.id;
                async move {
                    if id > 16 {
                        sleep(FAST.window * 2).await;
                    }
                    true
                }
            },
        )
        .await
        .unwrap_err();
        assert_eq!(hold.outcome, "switch_downstream_health_failed");
        assert_eq!(hold.detail["device_ids"], serde_json::json!(ids[16..]));
        assert_eq!(calls.load(Ordering::Relaxed), 32);
    }

    async fn database() -> sqlx::SqlitePool {
        let pool = sqlx::SqlitePool::connect("sqlite::memory:").await.unwrap();
        crate::bootstrap::storage::MIGRATIONS
            .run(&pool)
            .await
            .unwrap();
        sqlx::raw_sql(
            "INSERT INTO sites (id, name) VALUES (1, 'a'), (2, 'b');
             INSERT INTO secret_versions VALUES ('s2', 1, 'verified', 1, 's2');
             INSERT INTO devices (id, ip, site_id, vendor, model, role, secret_id, secret_version,
                                  verified_serial, pinned_fingerprint)
             VALUES (2, '192.0.2.2', 1, 'tachyon', 'TNA-301', 'ap', 's2', 1, 'serial-2', zeroblob(32));",
        )
        .execute(&pool)
        .await
        .unwrap();
        pool
    }

    #[tokio::test]
    async fn freeze_selects_only_healthy_same_site_non_switch_devices() {
        let pool = database().await;
        sqlx::raw_sql(
            "INSERT INTO secret_versions VALUES ('s1', 1, 'verified', 1, ''), ('s3', 1, 'verified', 1, ''),
               ('s4', 1, 'verified', 1, ''), ('s5', 1, 'verified', 1, ''), ('s6', 1, 'verified', 1, ''),
               ('s7', 1, 'verified', 1, ''), ('s8', 1, 'verified', 1, ''), ('s9', 1, 'verified', 1, ''),
               ('s10', 1, 'verified', 1, '');
             INSERT INTO devices (id, ip, site_id, vendor, model, role, parent_device_id, secret_id,
                                  secret_version, verified_serial, pinned_fingerprint, measured_status,
                                  observed_at, last_error, pending_fingerprint)
             VALUES
               (1, '192.0.2.1', 1, 'tachyon', 'TNS-100', 'switch', NULL, 's1', 1, 'sw', zeroblob(32), 'online', unixepoch(), NULL, NULL),
               (3, '192.0.2.3', 1, 'tachyon', 'TNA-301', 'cpe', 2, 's3', 1, 'serial-3', zeroblob(32), 'online', unixepoch(), NULL, NULL),
               (4, '192.0.2.4', 1, 'tachyon', 'TNA-301', 'ap', NULL, 's4', 1, 'serial-4', zeroblob(32), 'offline', unixepoch(), NULL, NULL),
               (5, '192.0.2.5', 1, 'tachyon', 'TNA-301', 'ap', NULL, 's5', 1, 'serial-5', zeroblob(32), 'online', unixepoch(), 'timeout', NULL),
               (6, '192.0.2.6', 1, 'tachyon', 'TNA-301', 'ap', NULL, 's6', 1, NULL, zeroblob(32), 'online', unixepoch(), NULL, NULL),
               (7, '192.0.2.7', 1, 'tachyon', 'TNA-301', 'ap', NULL, 's7', 1, 'serial-7', zeroblob(32), 'online', unixepoch() - 600, NULL, NULL),
               (8, '192.0.2.8', 1, 'tachyon', 'TNS-100', 'switch', NULL, 's8', 1, 'serial-8', zeroblob(32), 'online', unixepoch(), NULL, NULL),
               (9, '192.0.2.9', 2, 'tachyon', 'TNA-301', 'ap', NULL, 's9', 1, 'serial-9', zeroblob(32), 'online', unixepoch(), NULL, NULL),
               (10, '192.0.2.10', 1, 'tachyon', 'TNA-301', 'ap', NULL, 's10', 1, 'serial-10', zeroblob(32), 'online', unixepoch(), NULL, zeroblob(32));
             UPDATE devices SET measured_status='online', observed_at=unixepoch() WHERE id=2;",
        )
        .execute(&pool)
        .await
        .unwrap();
        // Offline, errored, unverified, stale, other switches, other sites and
        // pending pins are not frozen.
        assert_eq!(frozen_ids(&pool, 1).await.unwrap(), [(2, 1), (3, 1)]);
    }

    #[tokio::test]
    async fn moved_or_changed_downstream_device_does_not_recover() {
        let pool = database().await;
        let device = |site_id| Downstream {
            id: 2,
            site_id,
            context: context(2),
        };
        // Site 2 differs from the stored site 1; no read is attempted.
        assert!(!downstream_recovered(&pool, &device(2)).await);
        sqlx::query("UPDATE devices SET verified_serial='other' WHERE id=2")
            .execute(&pool)
            .await
            .unwrap();
        assert!(!downstream_recovered(&pool, &device(1)).await);
        sqlx::query("DELETE FROM devices WHERE id=2")
            .execute(&pool)
            .await
            .unwrap();
        assert!(!downstream_recovered(&pool, &device(1)).await);
    }
}
