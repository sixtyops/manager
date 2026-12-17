use std::{
    collections::{HashMap, VecDeque},
    hash::Hash,
    net::IpAddr,
    sync::Arc,
    time::{Duration, Instant},
};

use super::AuthError;

const IP_WINDOW: Duration = Duration::from_secs(300);
const NAME_WINDOW: Duration = Duration::from_secs(60);
const IP_LIMIT: usize = 20;
const NAME_LIMIT: usize = 10;
const MAX_BUCKETS: usize = 4096;

#[derive(Default)]
pub(super) struct Limits {
    setup: HashMap<IpAddr, Window>,
    login: HashMap<IpAddr, Window>,
    names: HashMap<(IpAddr, String), NameBucket>,
}

impl Limits {
    pub(super) fn setup(&mut self, ip: IpAddr) -> Result<(), AuthError> {
        let now = Instant::now();
        let bucket = bucket(&mut self.setup, ip, |entry| entry.active(now, IP_WINDOW))?;
        bucket.check(now, IP_WINDOW, IP_LIMIT)?;
        bucket.failures.push_back(now);
        Ok(())
    }

    pub(super) fn reserve(&mut self, ip: IpAddr, name: String) -> Result<Attempt, AuthError> {
        let now = Instant::now();
        let peer = bucket(&mut self.login, ip, |entry| entry.active(now, IP_WINDOW))?;
        peer.check(now, IP_WINDOW, IP_LIMIT)?;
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
            _peer: Arc::clone(&peer.pending),
            _user: Arc::clone(&user.window.pending),
        })
    }

    pub(super) fn succeed(&mut self, ip: IpAddr, name: &str, attempt: Attempt) {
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
        let peer = self.login.get_mut(&ip).ok_or(AuthError::Crypto)?;
        let user = self
            .names
            .get_mut(&(ip, name.to_owned()))
            .ok_or(AuthError::Crypto)?;
        let now = Instant::now();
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

    pub(super) fn lock_name(
        &mut self,
        ip: IpAddr,
        name: &str,
        lockout: Lockout,
    ) -> Result<(), AuthError> {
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
