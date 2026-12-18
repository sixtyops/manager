//! Reboot detection and reconnect pacing for firmware upgrades.
//!
//! Avoids hammering `/cgi.lua/login` immediately after reboot (which can hang
//! legacy `<= 1.15.0` firmware) while keeping post-boot detection responsive:
//! 1. Firmware-aware quiet boot floor (`45s` for `>= 1.15.1`, `75s` for `<= 1.15.0`, `0s` on loopback).
//! 2. Lightweight TCP `:443` readiness probe (`5s` interval) before sending any HTTP/TLS traffic.
//! 3. Stepped HTTPS login/identity backoff (`10s -> 15s -> 20s -> 25s -> 30s` cap) until deadline.

use std::{future::Future, net::SocketAddr, time::Duration};

use crate::read_contract::ReadError;

use tokio::{
    net::TcpStream,
    time::{Instant, sleep_until, timeout, timeout_at},
};

const MODERN_BOOT_FLOOR: Duration = Duration::from_secs(45);
const LEGACY_BOOT_FLOOR: Duration = Duration::from_secs(75);
const MODERN_DEADLINE: Duration = Duration::from_secs(300);
const LEGACY_DEADLINE: Duration = Duration::from_secs(420);
const TCP_PROBE_INTERVAL: Duration = Duration::from_secs(5);
const TCP_PROBE_TIMEOUT: Duration = Duration::from_secs(3);
const LOGIN_BACKOFF_INITIAL: Duration = Duration::from_secs(10);
const LOGIN_BACKOFF_STEP: Duration = Duration::from_secs(5);
const LOGIN_BACKOFF_CAP: Duration = Duration::from_secs(30);

const LOOPBACK_DEADLINE: Duration = Duration::from_secs(30);
const LOOPBACK_TCP_INTERVAL: Duration = Duration::from_millis(50);
const LOOPBACK_TCP_TIMEOUT: Duration = Duration::from_millis(500);
const LOOPBACK_LOGIN_INITIAL: Duration = Duration::from_millis(100);
const LOOPBACK_LOGIN_STEP: Duration = Duration::from_millis(100);
const LOOPBACK_LOGIN_CAP: Duration = Duration::from_millis(500);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct ReconnectPolicy {
    pub(super) boot_floor: Duration,
    pub(super) tcp_probe_interval: Duration,
    pub(super) tcp_probe_timeout: Duration,
    pub(super) login_backoff_initial: Duration,
    pub(super) login_backoff_step: Duration,
    pub(super) login_backoff_cap: Duration,
    pub(super) total_deadline: Duration,
}

impl ReconnectPolicy {
    pub(super) fn for_vendor(vendor: &str, starting_version: &str, is_loopback: bool) -> Self {
        #[cfg(feature = "bench")]
        if vendor == "mikrotik" && is_loopback {
            let mut policy = Self::for_firmware("2.0.0", false);
            policy.boot_floor = Duration::from_secs(15);
            return policy;
        }
        if is_loopback || vendor == "tachyon" {
            return Self::for_firmware(starting_version, is_loopback);
        }
        let mut policy = Self::for_firmware("2.0.0", false);
        policy.total_deadline = Duration::from_secs(600);
        policy
    }

    pub(super) fn for_firmware(starting_version: &str, is_loopback: bool) -> Self {
        if is_loopback {
            return Self {
                boot_floor: Duration::ZERO,
                tcp_probe_interval: LOOPBACK_TCP_INTERVAL,
                tcp_probe_timeout: LOOPBACK_TCP_TIMEOUT,
                login_backoff_initial: LOOPBACK_LOGIN_INITIAL,
                login_backoff_step: LOOPBACK_LOGIN_STEP,
                login_backoff_cap: LOOPBACK_LOGIN_CAP,
                total_deadline: LOOPBACK_DEADLINE,
            };
        }
        if is_legacy_tachyon_version(starting_version) {
            Self {
                boot_floor: LEGACY_BOOT_FLOOR,
                tcp_probe_interval: TCP_PROBE_INTERVAL,
                tcp_probe_timeout: TCP_PROBE_TIMEOUT,
                login_backoff_initial: LOGIN_BACKOFF_INITIAL,
                login_backoff_step: LOGIN_BACKOFF_STEP,
                login_backoff_cap: LOGIN_BACKOFF_CAP,
                total_deadline: LEGACY_DEADLINE,
            }
        } else {
            Self {
                boot_floor: MODERN_BOOT_FLOOR,
                tcp_probe_interval: TCP_PROBE_INTERVAL,
                tcp_probe_timeout: TCP_PROBE_TIMEOUT,
                login_backoff_initial: LOGIN_BACKOFF_INITIAL,
                login_backoff_step: LOGIN_BACKOFF_STEP,
                login_backoff_cap: LOGIN_BACKOFF_CAP,
                total_deadline: MODERN_DEADLINE,
            }
        }
    }
}

/// Returns true for Tachyon firmware `<= 1.15.0` or unparseable versions (fail-safe).
pub(super) fn is_legacy_tachyon_version(version: &str) -> bool {
    let Some(parsed) = parse_major_minor_patch(version) else {
        return true;
    };
    parsed <= (1, 15, 0)
}

fn parse_major_minor_patch(version: &str) -> Option<(u32, u32, u32)> {
    let trimmed = version.trim().strip_prefix('v').unwrap_or(version.trim());
    let mut parts = trimmed.split(['.', '-']);
    let major = parts.next()?.parse::<u32>().ok()?;
    let minor = parts.next()?.parse::<u32>().ok()?;
    let patch = parts.next()?.parse::<u32>().ok()?;
    Some((major, minor, patch))
}

pub(super) enum Observation {
    Uptime(Option<f64>),
    TargetRunning(bool),
}

impl Observation {
    fn proves_reboot(&self, baseline: Option<f64>) -> bool {
        match self {
            Self::Uptime(uptime) => uptime
                .zip(baseline)
                .is_some_and(|(now, before)| now < before),
            Self::TargetRunning(target_running) => *target_running,
        }
    }
}

pub(super) async fn wait_for_reconnect<F, Fut>(
    address: SocketAddr,
    policy: ReconnectPolicy,
    baseline: Option<f64>,
    mut connect: F,
) -> Result<(), ()>
where
    F: FnMut() -> Fut,
    Fut: Future<Output = Result<Observation, ReadError>>,
{
    let deadline = Instant::now() + policy.total_deadline;

    sleep_until((Instant::now() + policy.boot_floor).min(deadline)).await;

    let mut dropped = false;
    let mut backoff = policy.login_backoff_initial;
    while Instant::now() < deadline {
        let budget = policy
            .tcp_probe_timeout
            .min(deadline.saturating_duration_since(Instant::now()));
        if !matches!(
            timeout(budget, TcpStream::connect(address)).await,
            Ok(Ok(_))
        ) {
            dropped = true;
            sleep_until((Instant::now() + policy.tcp_probe_interval).min(deadline)).await;
            continue;
        }

        match timeout_at(deadline, connect()).await {
            Ok(Ok(observation)) => {
                if dropped || observation.proves_reboot(baseline) {
                    return Ok(());
                }
            }
            Ok(Err(ReadError::Transport)) => dropped = true,
            Ok(Err(ReadError::IdentityMismatch)) | Err(_) => return Err(()),
            Ok(Err(_)) => {}
        }
        sleep_until((Instant::now() + backoff).min(deadline)).await;
        backoff = backoff
            .saturating_add(policy.login_backoff_step)
            .min(policy.login_backoff_cap);
    }
    Err(())
}

#[cfg(test)]
mod tests {
    use std::sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    };

    use tokio::net::TcpListener;

    use super::*;

    #[test]
    fn legacy_version_detection_handles_formats_and_unknown() {
        assert!(is_legacy_tachyon_version("1.14.9"));
        assert!(is_legacy_tachyon_version("1.15.0"));
        assert!(is_legacy_tachyon_version("1.15.0-rev-54321"));
        assert!(is_legacy_tachyon_version("1.15.0.54321"));
        assert!(is_legacy_tachyon_version("v1.15.0-r54321"));
        assert!(is_legacy_tachyon_version("unknown"));
        assert!(!is_legacy_tachyon_version("1.15.1"));
        assert!(!is_legacy_tachyon_version("1.15.1-rev-8541"));
        assert!(!is_legacy_tachyon_version("1.15.2.55273"));
        assert!(!is_legacy_tachyon_version("1.16.0"));
    }

    #[test]
    fn reconnect_policy_uses_extended_floor_and_deadline_for_legacy_firmware() {
        let legacy = ReconnectPolicy::for_firmware("1.15.0.54000", false);
        let modern = ReconnectPolicy::for_firmware("1.15.2.55273", false);
        let loopback = ReconnectPolicy::for_firmware("1.15.0", true);
        assert_eq!(legacy.boot_floor, Duration::from_secs(75));
        assert_eq!(legacy.total_deadline, Duration::from_secs(420));
        assert_eq!(modern.boot_floor, Duration::from_secs(45));
        assert_eq!(modern.total_deadline, Duration::from_secs(300));
        assert_eq!(loopback.boot_floor, Duration::ZERO);
    }

    #[tokio::test]
    async fn waits_for_tcp_readiness_before_calling_login() -> Result<(), Box<dyn std::error::Error>>
    {
        let probe_listener = TcpListener::bind("127.0.0.1:0").await?;
        let address = probe_listener.local_addr()?;
        drop(probe_listener);

        let policy = ReconnectPolicy {
            boot_floor: Duration::from_millis(20),
            tcp_probe_interval: Duration::from_millis(20),
            tcp_probe_timeout: Duration::from_millis(100),
            login_backoff_initial: Duration::from_millis(20),
            login_backoff_step: Duration::from_millis(20),
            login_backoff_cap: Duration::from_millis(60),
            total_deadline: Duration::from_secs(5),
        };
        let login_calls = Arc::new(AtomicUsize::new(0));
        let calls_for_cb = Arc::clone(&login_calls);

        let rebind = tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(80)).await;
            let listener = TcpListener::bind(address).await?;
            for _ in 0..2 {
                listener.accept().await?;
            }
            Ok::<_, std::io::Error>(())
        });

        let result = wait_for_reconnect(address, policy, None, move || {
            let calls = Arc::clone(&calls_for_cb);
            async move {
                if calls.fetch_add(1, Ordering::SeqCst) == 0 {
                    Err(ReadError::Authentication)
                } else {
                    Ok(Observation::Uptime(None))
                }
            }
        })
        .await;

        rebind.await??;
        assert!(result.is_ok());
        assert_eq!(login_calls.load(Ordering::SeqCst), 2);
        Ok(())
    }
    #[tokio::test]
    async fn waits_for_uptime_to_decrease_on_a_reachable_radio() -> std::io::Result<()> {
        let listener = TcpListener::bind("127.0.0.1:0").await?;
        let policy = ReconnectPolicy::for_firmware("1.15.2", true);
        let mut readings = [None, Some(100.0), Some(101.0), Some(1.0)].into_iter();
        let result = wait_for_reconnect(listener.local_addr()?, policy, Some(100.0), || {
            std::future::ready(Ok(Observation::Uptime(
                readings.next().expect("expected uptime probe"),
            )))
        })
        .await;
        assert_eq!(result, Ok(()));
        assert_eq!(readings.len(), 0);
        Ok(())
    }

    fn switch_policy(floor: Duration, deadline: Duration) -> ReconnectPolicy {
        ReconnectPolicy {
            boot_floor: floor,
            total_deadline: deadline,
            ..ReconnectPolicy::for_firmware("1.12.9.54736", true)
        }
    }

    #[tokio::test]
    async fn switch_without_uptime_waits_the_floor_then_needs_the_target() -> std::io::Result<()> {
        let listener = TcpListener::bind("127.0.0.1:0").await?;
        let floor = Duration::from_millis(300);
        let started = Instant::now();
        let mut first_read = None;
        let mut readings = [false, false, true].into_iter();
        let result = wait_for_reconnect(
            listener.local_addr()?,
            switch_policy(floor, Duration::from_secs(10)),
            None,
            || {
                first_read.get_or_insert_with(Instant::now);
                std::future::ready(Ok(Observation::TargetRunning(
                    readings.next().expect("expected switch read"),
                )))
            },
        )
        .await;
        assert_eq!(result, Ok(()));
        assert_eq!(readings.len(), 0);
        assert!(first_read.is_some_and(|read| read.duration_since(started) >= floor));
        Ok(())
    }

    #[tokio::test]
    async fn switch_on_the_old_version_times_out() -> std::io::Result<()> {
        let listener = TcpListener::bind("127.0.0.1:0").await?;
        let result = wait_for_reconnect(
            listener.local_addr()?,
            switch_policy(Duration::ZERO, Duration::from_millis(400)),
            None,
            || std::future::ready(Ok(Observation::TargetRunning(false))),
        )
        .await;
        assert_eq!(result, Err(()));
        Ok(())
    }

    #[tokio::test]
    async fn switch_identity_mismatch_stops_reconnect() -> std::io::Result<()> {
        let listener = TcpListener::bind("127.0.0.1:0").await?;
        let result = wait_for_reconnect(
            listener.local_addr()?,
            switch_policy(Duration::ZERO, Duration::from_secs(10)),
            None,
            || std::future::ready(Err(ReadError::IdentityMismatch)),
        )
        .await;
        assert_eq!(result, Err(()));
        Ok(())
    }
}
