use std::{
    collections::{HashMap, VecDeque},
    hash::Hash,
    net::IpAddr,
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
    setup: Buckets<IpAddr>,
    login: Buckets<IpAddr>,
    names: Buckets<String>,
}

impl Limits {
    pub(super) fn setup(&mut self, ip: IpAddr) -> Result<(), AuthError> {
        let now = Instant::now();
        let bucket = self.setup.bucket(ip, now, IP_WINDOW)?;
        bucket.check(now, IP_WINDOW, IP_LIMIT)?;
        bucket.attempts.push_back(now);
        Ok(())
    }

    pub(super) fn check_login(&mut self, ip: IpAddr, name: &str) -> Result<(), AuthError> {
        let now = Instant::now();
        self.login
            .bucket(ip, now, IP_WINDOW)?
            .check(now, IP_WINDOW, IP_LIMIT)?;
        self.names
            .bucket(name.to_owned(), now, NAME_WINDOW)?
            .check(now, NAME_WINDOW, NAME_LIMIT)
    }

    pub(super) fn failed_login(&mut self, ip: IpAddr, name: String) -> Result<bool, AuthError> {
        let now = Instant::now();
        let ip = self.login.bucket(ip, now, IP_WINDOW)?;
        if ip.attempts.len() < IP_LIMIT {
            ip.attempts.push_back(now);
        }
        let name = self.names.bucket(name, now, NAME_WINDOW)?;
        if name.lock_until.is_some_and(|deadline| deadline > now) {
            return Ok(false);
        }
        name.attempts.push_back(now);
        if name.attempts.len() < NAME_LIMIT {
            return Ok(false);
        }
        name.attempts.clear();
        name.lock_until = Some(now + NAME_WINDOW);
        Ok(true)
    }

    pub(super) fn clear_login(&mut self, ip: IpAddr, name: &str) {
        self.login.0.remove(&ip);
        self.names.0.remove(name);
    }
}

struct Buckets<K>(HashMap<K, Bucket>);

impl<K> Default for Buckets<K> {
    fn default() -> Self {
        Self(HashMap::new())
    }
}

impl<K: Eq + Hash> Buckets<K> {
    fn bucket(&mut self, key: K, now: Instant, window: Duration) -> Result<&mut Bucket, AuthError> {
        if self.0.len() >= MAX_BUCKETS && !self.0.contains_key(&key) {
            self.0.retain(|_, bucket| {
                bucket.lock_until.is_some_and(|until| until > now)
                    || bucket.attempts.back().is_some_and(|at| *at + window > now)
            });
            if self.0.len() >= MAX_BUCKETS {
                return Err(AuthError::Limited(window.as_secs()));
            }
        }
        let bucket = self.0.entry(key).or_default();
        while bucket
            .attempts
            .front()
            .is_some_and(|at| *at + window <= now)
        {
            bucket.attempts.pop_front();
        }
        Ok(bucket)
    }
}

#[derive(Default)]
struct Bucket {
    attempts: VecDeque<Instant>,
    lock_until: Option<Instant>,
}

impl Bucket {
    fn check(&self, now: Instant, window: Duration, limit: usize) -> Result<(), AuthError> {
        let until = self.lock_until.filter(|until| *until > now).or_else(|| {
            self.attempts
                .front()
                .filter(|_| self.attempts.len() >= limit)
                .map(|at| *at + window)
        });
        match until {
            Some(until) => Err(AuthError::Limited((until - now).as_secs() + 1)),
            None => Ok(()),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn username_lock_applies_across_ips() -> Result<(), AuthError> {
        let mut limits = Limits::default();
        let first = IpAddr::from([127, 0, 0, 1]);
        let second = IpAddr::from([127, 0, 0, 2]);
        for _ in 1..NAME_LIMIT {
            assert!(!limits.failed_login(first, "admin".into())?);
        }
        assert!(limits.failed_login(first, "admin".into())?);
        assert!(matches!(
            limits.check_login(second, "admin"),
            Err(AuthError::Limited(_))
        ));
        assert!(limits.check_login(second, "viewer").is_ok());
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
