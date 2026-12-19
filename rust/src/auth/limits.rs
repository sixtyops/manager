use std::{
    collections::{HashMap, VecDeque},
    hash::Hash,
    net::{IpAddr, Ipv6Addr},
    sync::Arc,
    time::{Duration, Instant},
};

use super::AuthError;

const IP_WINDOW: Duration = Duration::from_mins(5);
const NAME_WINDOW: Duration = Duration::from_mins(1);
const IP_LIMIT: usize = 20;
const NAME_LIMIT: usize = 10;
const MAX_BUCKETS: usize = 4096;
// Failures for one username across all peers before each login attempt is delayed.
// The delay never locks the account, so an admin can always log in, even after a restart.
const ACCOUNT_WINDOW: Duration = Duration::from_mins(15);
const ACCOUNT_LIMIT: u32 = 30;
const ACCOUNT_DELAY_MIN: Duration = Duration::from_secs(1);
const ACCOUNT_DELAY_STEP: Duration = Duration::from_millis(100);
const ACCOUNT_DELAY_MAX: Duration = Duration::from_secs(2);

#[derive(Default)]
pub(super) struct Limits {
    setup: HashMap<IpAddr, Window>,
    login: HashMap<IpAddr, Window>,
    names: HashMap<(IpAddr, String), NameBucket>,
    accounts: HashMap<String, Account>,
}

impl Limits {
    pub(super) fn setup(&mut self, ip: IpAddr) -> Result<(), AuthError> {
        let ip = peer_key(ip);
        let now = Instant::now();
        let bucket = bucket(&mut self.setup, ip, |entry| entry.active(now, IP_WINDOW))?;
        bucket.check(now, IP_WINDOW, IP_LIMIT)?;
        bucket.failures.push_back(now);
        Ok(())
    }

    pub(super) fn reserve(&mut self, ip: IpAddr, name: String) -> Result<Attempt, AuthError> {
        let ip = peer_key(ip);
        let now = Instant::now();
        let peer = bucket(&mut self.login, ip, |entry| entry.active(now, IP_WINDOW))?;
        peer.check(now, IP_WINDOW, IP_LIMIT)?;
        let peer = Arc::clone(&peer.pending);
        let user = bucket(&mut self.names, (ip, name), |entry| {
            entry.window.active(now, NAME_WINDOW)
                || entry.lock_until > Some(now)
                || entry.auditing()
        })?;
        if let Some(until) = user.lock_until.filter(|until| *until > now) {
            return Err(AuthError::Limited(retry_after(until, now)));
        }
        if user.auditing() {
            return Err(AuthError::Limited(1));
        }
        user.window.check(now, NAME_WINDOW, NAME_LIMIT)?;
        Ok(Attempt {
            started: now,
            _peer: peer,
            _user: Arc::clone(&user.window.pending),
        })
    }

    pub(super) fn succeed(&mut self, ip: IpAddr, name: &str, attempt: Attempt) {
        let ip = peer_key(ip);
        if let Some(peer) = self.login.get_mut(&ip) {
            peer.clear_before(attempt.started);
        }
        if let Some(user) = self.names.get_mut(&(ip, name.to_owned())) {
            user.window.clear_before(attempt.started);
        }
        drop(attempt);
    }

    pub(super) fn reject(
        &mut self,
        ip: IpAddr,
        name: &str,
        attempt: Attempt,
    ) -> Result<Option<Lockout>, AuthError> {
        let ip = peer_key(ip);
        let now = Instant::now();
        self.fail_account(name, now);
        let peer = self.login.get_mut(&ip).ok_or(AuthError::Crypto)?;
        let user = self
            .names
            .get_mut(&(ip, name.to_owned()))
            .ok_or(AuthError::Crypto)?;
        peer.failures.push_back(now);
        user.window.prune(now, NAME_WINDOW);
        drop(attempt);
        if user.window.failures.len() + 1 == NAME_LIMIT {
            return Ok(Some(Lockout {
                _pending: Arc::clone(&user.pending_audit),
            }));
        }
        user.window.failures.push_back(now);
        Ok(None)
    }

    // Delay to sleep before a login for this username. Sleep after the mutex guard drops.
    pub(super) fn account_delay(&self, name: &str) -> Duration {
        self.account_delay_at(name, Instant::now())
    }

    fn account_delay_at(&self, name: &str, now: Instant) -> Duration {
        self.accounts
            .get(name)
            .filter(|account| account.active(now))
            .and_then(|account| account.failures.checked_sub(ACCOUNT_LIMIT))
            .map_or(Duration::ZERO, |extra| {
                ACCOUNT_DELAY_MIN
                    .saturating_add(ACCOUNT_DELAY_STEP.saturating_mul(extra))
                    .min(ACCOUNT_DELAY_MAX)
            })
    }

    fn fail_account(&mut self, name: &str, now: Instant) {
        if self.accounts.len() >= MAX_BUCKETS && !self.accounts.contains_key(name) {
            self.accounts.retain(|_, account| account.active(now));
            // Evict the least-attacked name so one-shot names cannot push out an attacked account.
            if self.accounts.len() >= MAX_BUCKETS
                && let Some(victim) = self
                    .accounts
                    .iter()
                    .min_by_key(|(_, account)| (account.failures, account.window_start))
                    .map(|(key, _)| key.clone())
            {
                self.accounts.remove(&victim);
            }
        }
        let account = self.accounts.entry(name.to_owned()).or_insert(Account {
            window_start: now,
            failures: 0,
        });
        if !account.active(now) {
            account.window_start = now;
            account.failures = 0;
        }
        account.failures = account.failures.saturating_add(1);
        if account.failures == ACCOUNT_LIMIT {
            tracing::warn!(
                name: "auth.account_brute_force",
                username = name,
                failures = ACCOUNT_LIMIT,
                window_secs = ACCOUNT_WINDOW.as_secs(),
                "auth.account_brute_force"
            );
        }
    }

    pub(super) fn lock_name(
        &mut self,
        ip: IpAddr,
        name: &str,
        lockout: Lockout,
    ) -> Result<(), AuthError> {
        let ip = peer_key(ip);
        let user = self
            .names
            .get_mut(&(ip, name.to_owned()))
            .ok_or(AuthError::Crypto)?;
        user.window.failures.clear();
        user.lock_until = Some(Instant::now() + NAME_WINDOW);
        drop(lockout);
        Ok(())
    }
}

// A live attempt holds one reference per bucket. Dropping the attempt releases both slots.
pub(super) struct Attempt {
    started: Instant,
    _peer: Arc<()>,
    _user: Arc<()>,
}

// Reserve the last username slot until the audit commits. A failed write drops the reservation.
pub(super) struct Lockout {
    _pending: Arc<()>,
}

// Global per-username failures across all peers in a fixed window.
struct Account {
    window_start: Instant,
    failures: u32,
}

impl Account {
    fn active(&self, now: Instant) -> bool {
        self.window_start + ACCOUNT_WINDOW > now
    }
}

#[derive(Default)]
struct NameBucket {
    window: Window,
    lock_until: Option<Instant>,
    pending_audit: Arc<()>,
}

impl NameBucket {
    fn auditing(&self) -> bool {
        Arc::strong_count(&self.pending_audit) > 1
    }
}

#[derive(Default)]
struct Window {
    failures: VecDeque<Instant>,
    pending: Arc<()>,
}

impl Window {
    fn active(&self, now: Instant, window: Duration) -> bool {
        Arc::strong_count(&self.pending) > 1
            || self.failures.back().is_some_and(|at| *at + window > now)
    }

    fn check(&mut self, now: Instant, window: Duration, limit: usize) -> Result<(), AuthError> {
        self.prune(now, window);
        let in_flight = Arc::strong_count(&self.pending) - 1;
        if self.failures.len() + in_flight >= limit {
            let until = self.failures.front().map_or(now, |at| *at + window);
            return Err(AuthError::Limited(retry_after(until, now)));
        }
        Ok(())
    }

    fn prune(&mut self, now: Instant, window: Duration) {
        while self.failures.front().is_some_and(|at| *at + window <= now) {
            self.failures.pop_front();
        }
    }

    fn clear_before(&mut self, cutoff: Instant) {
        while self.failures.front().is_some_and(|at| *at < cutoff) {
            self.failures.pop_front();
        }
    }
}

fn bucket<K: Eq + Hash, V: Default>(
    buckets: &mut HashMap<K, V>,
    key: K,
    active: impl Fn(&V) -> bool,
) -> Result<&mut V, AuthError> {
    if buckets.len() >= MAX_BUCKETS && !buckets.contains_key(&key) {
        buckets.retain(|_, entry| active(entry));
        if buckets.len() >= MAX_BUCKETS {
            return Err(AuthError::Limited(1));
        }
    }
    Ok(buckets.entry(key).or_default())
}

// Bucket IPv6 peers by /64 so one host cannot rotate addresses inside its prefix.
// IPv4 and IPv4-mapped IPv6 peers keep an exact /32 bucket.
fn peer_key(ip: IpAddr) -> IpAddr {
    match ip.to_canonical() {
        IpAddr::V6(v6) => IpAddr::V6(Ipv6Addr::from_bits(v6.to_bits() & !u128::from(u64::MAX))),
        v4 @ IpAddr::V4(_) => v4,
    }
}

fn retry_after(until: Instant, now: Instant) -> u64 {
    until.saturating_duration_since(now).as_secs() + 1
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn username_slots_are_scoped_to_the_peer() -> Result<(), AuthError> {
        let mut limits = Limits::default();
        let first = IpAddr::from([127, 0, 0, 1]);
        let second = IpAddr::from([127, 0, 0, 2]);
        let mut attempts = (0..NAME_LIMIT)
            .map(|_| limits.reserve(first, "admin".into()))
            .collect::<Result<Vec<_>, _>>()?;
        assert!(matches!(
            limits.reserve(first, "admin".into()),
            Err(AuthError::Limited(_))
        ));
        assert!(limits.reserve(second, "admin".into()).is_ok());
        attempts.pop();
        assert!(limits.reserve(first, "admin".into()).is_ok());
        Ok(())
    }

    #[test]
    fn ip_slots_include_in_flight_attempts_across_usernames() -> Result<(), AuthError> {
        let mut limits = Limits::default();
        let ip = IpAddr::from([127, 0, 0, 1]);
        let attempts = (0..IP_LIMIT)
            .map(|index| limits.reserve(ip, format!("user{index}")))
            .collect::<Result<Vec<_>, _>>()?;
        assert!(matches!(
            limits.reserve(ip, "admin".into()),
            Err(AuthError::Limited(_))
        ));
        drop(attempts);
        assert!(limits.reserve(ip, "admin".into()).is_ok());
        Ok(())
    }

    #[test]
    fn success_preserves_failures_completed_after_reservation() -> Result<(), AuthError> {
        let mut limits = Limits::default();
        let ip = IpAddr::from([127, 0, 0, 1]);
        let success = limits.reserve(ip, "admin".into())?;
        for _ in 1..NAME_LIMIT {
            let attempt = limits.reserve(ip, "admin".into())?;
            assert!(limits.reject(ip, "admin", attempt)?.is_none());
        }
        limits.succeed(ip, "admin", success);
        let attempt = limits.reserve(ip, "admin".into())?;
        let lockout = limits
            .reject(ip, "admin", attempt)?
            .ok_or(AuthError::Crypto)?;
        assert!(matches!(
            limits.reserve(ip, "admin".into()),
            Err(AuthError::Limited(_))
        ));
        limits.lock_name(ip, "admin", lockout)?;
        assert!(
            limits
                .reserve(IpAddr::from([127, 0, 0, 2]), "admin".into())
                .is_ok()
        );
        assert!(matches!(
            limits.reserve(ip, "admin".into()),
            Err(AuthError::Limited(_))
        ));
        Ok(())
    }

    fn v6(prefix: u16, host: u16) -> IpAddr {
        IpAddr::from([0x2001, 0xdb8, 0, prefix, 0, 0, 0, host])
    }

    fn fail(limits: &mut Limits, ip: IpAddr, name: &str) -> Result<(), AuthError> {
        let attempt = limits.reserve(ip, name.into())?;
        limits.reject(ip, name, attempt)?;
        Ok(())
    }

    #[test]
    fn ipv6_peers_in_one_slash_64_share_buckets() -> Result<(), AuthError> {
        let mut limits = Limits::default();
        for host in 0..NAME_LIMIT - 1 {
            fail(
                &mut limits,
                v6(0, u16::try_from(host + 1).unwrap_or(u16::MAX)),
                "admin",
            )?;
        }
        let attempt = limits.reserve(v6(0, 0x1000), "admin".into())?;
        let lockout = limits
            .reject(v6(0, 0x1001), "admin", attempt)?
            .ok_or(AuthError::Crypto)?;
        limits.lock_name(v6(0, 0x1002), "admin", lockout)?;
        assert!(matches!(
            limits.reserve(v6(0, 0x2000), "admin".into()),
            Err(AuthError::Limited(_))
        ));
        assert!(limits.reserve(v6(1, 1), "admin".into()).is_ok());

        let mut limits = Limits::default();
        let _held = (0..IP_LIMIT)
            .map(|index| {
                let host = u16::try_from(index + 1).unwrap_or(u16::MAX);
                limits.reserve(v6(0, host), format!("user{index}"))
            })
            .collect::<Result<Vec<_>, _>>()?;
        assert!(matches!(
            limits.reserve(v6(0, 0xffff), "admin".into()),
            Err(AuthError::Limited(_))
        ));
        assert!(limits.reserve(v6(1, 0xffff), "admin".into()).is_ok());
        Ok(())
    }

    #[test]
    fn ipv4_peers_keep_exact_buckets() -> Result<(), AuthError> {
        let mut limits = Limits::default();
        let ip = IpAddr::from([192, 0, 2, 1]);
        let _held = (0..IP_LIMIT)
            .map(|index| limits.reserve(ip, format!("user{index}")))
            .collect::<Result<Vec<_>, _>>()?;
        let mapped = IpAddr::from(std::net::Ipv4Addr::new(192, 0, 2, 1).to_ipv6_mapped());
        assert!(matches!(
            limits.reserve(mapped, "admin".into()),
            Err(AuthError::Limited(_))
        ));
        assert!(
            limits
                .reserve(IpAddr::from([192, 0, 2, 2]), "admin".into())
                .is_ok()
        );
        let neighbour = IpAddr::from(std::net::Ipv4Addr::new(192, 0, 2, 3).to_ipv6_mapped());
        assert!(limits.reserve(neighbour, "admin".into()).is_ok());
        Ok(())
    }

    #[test]
    fn peer_key_masks_only_ipv6_host_bits() {
        assert_eq!(
            peer_key(
                "2001:db8:1:2:aaaa:bbbb:cccc:dddd"
                    .parse()
                    .unwrap_or(v6(9, 9))
            ),
            "2001:db8:1:2::".parse().unwrap_or(v6(9, 9)),
        );
        assert_eq!(
            peer_key(IpAddr::from([203, 0, 113, 9])),
            IpAddr::from([203, 0, 113, 9])
        );
        assert_eq!(
            peer_key("::ffff:203.0.113.9".parse().unwrap_or(v6(9, 9))),
            IpAddr::from([203, 0, 113, 9])
        );
    }

    #[test]
    fn account_delay_spans_rotating_peers_without_blocking_login() -> Result<(), AuthError> {
        // A fresh table models a restart: no last-success peer is known.
        let mut limits = Limits::default();
        for index in 0..ACCOUNT_LIMIT {
            let prefix = u16::try_from(index + 1).unwrap_or(u16::MAX);
            assert_eq!(limits.account_delay("admin"), Duration::ZERO);
            fail(&mut limits, v6(prefix, 1), "admin")?;
        }
        assert_eq!(limits.account_delay("admin"), ACCOUNT_DELAY_MIN);
        assert_eq!(limits.account_delay("operator"), Duration::ZERO);
        for index in 0..20 {
            fail(&mut limits, IpAddr::from([203, 0, 113, index]), "admin")?;
        }
        assert_eq!(limits.account_delay("admin"), ACCOUNT_DELAY_MAX);
        // The admin still logs in from any new peer after the delay.
        let home = IpAddr::from([198, 51, 100, 7]);
        let attempt = limits.reserve(home, "admin".into())?;
        limits.succeed(home, "admin", attempt);
        assert!(limits.reserve(v6(0x1000, 1), "admin".into()).is_ok());
        Ok(())
    }

    #[test]
    fn account_delay_grows_then_expires_with_window() {
        let mut limits = Limits::default();
        let start = Instant::now();
        for _ in 0..ACCOUNT_LIMIT {
            limits.fail_account("admin", start);
        }
        assert_eq!(limits.account_delay_at("admin", start), ACCOUNT_DELAY_MIN);
        limits.fail_account("admin", start);
        assert_eq!(
            limits.account_delay_at("admin", start),
            ACCOUNT_DELAY_MIN + ACCOUNT_DELAY_STEP
        );
        let later = start + ACCOUNT_WINDOW;
        assert_eq!(limits.account_delay_at("admin", later), Duration::ZERO);
        limits.fail_account("admin", later);
        assert_eq!(limits.account_delay_at("admin", later), Duration::ZERO);
    }

    #[test]
    fn saturated_account_table_keeps_the_attacked_name() {
        let mut limits = Limits::default();
        let now = Instant::now();
        for _ in 0..ACCOUNT_LIMIT {
            limits.fail_account("admin", now);
        }
        for index in 0..MAX_BUCKETS + 64 {
            limits.fail_account(&format!("junk{index}"), now);
        }
        assert_eq!(limits.accounts.len(), MAX_BUCKETS);
        assert_eq!(limits.account_delay_at("admin", now), ACCOUNT_DELAY_MIN);
        limits.fail_account("admin", now);
        assert_eq!(
            limits.account_delay_at("admin", now),
            ACCOUNT_DELAY_MIN + ACCOUNT_DELAY_STEP
        );
        // Expired entries leave before live ones are evicted.
        let later = now + ACCOUNT_WINDOW;
        limits.fail_account("fresh", later);
        assert_eq!(limits.accounts.len(), 1);
    }

    #[test]
    fn setup_limits_attempts_by_peer() -> Result<(), AuthError> {
        let mut limits = Limits::default();
        let ip = IpAddr::from([127, 0, 0, 1]);
        for _ in 0..IP_LIMIT {
            limits.setup(ip)?;
        }
        assert!(matches!(limits.setup(ip), Err(AuthError::Limited(_))));
        Ok(())
    }
}
