//! A small in-memory limit on wrong codes and keys.
//!
//! Codes and keys are far too long to guess. The limit keeps a noisy or hostile
//! client from filling the write queue, and is counted per source address so
//! one client cannot lock out another.

use axum::extract::ConnectInfo;
use axum::http::{Extensions, HeaderMap};
use std::collections::HashMap;
use std::hash::Hash;
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::sync::{Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

const MAX_FAILURES: u32 = 10;
/// Sign-in pages one address may open in a minute.
const MAX_STARTS: u32 = 60;
const MAX_KEYS: usize = 4096;

/// Counts failures for each key and blocks it after ten within the window.
pub struct Limiter<K = IpAddr> {
    window: Duration,
    most: u32,
    failures: Mutex<HashMap<K, (Instant, u32)>>,
}

impl Default for Limiter {
    fn default() -> Self {
        Self::new(Duration::from_secs(60))
    }
}

impl Limiter {
    /// For requests that are fine by themselves, but not in large numbers.
    pub fn starts() -> Self {
        Self {
            most: MAX_STARTS,
            ..Self::default()
        }
    }
}

impl<K: Eq + Hash + Clone> Limiter<K> {
    pub fn new(window: Duration) -> Self {
        Self {
            window,
            most: MAX_FAILURES,
            failures: Mutex::default(),
        }
    }

    /// Take back one count that turned out not to be a guess.
    pub fn refund(&self, key: &K) {
        if let Some((_, count)) = self.lock().get_mut(key) {
            *count = count.saturating_sub(1);
        }
    }

    pub fn is_blocked(&self, key: &K) -> bool {
        self.blocked_at(key, Instant::now())
    }

    pub fn failed(&self, key: K) {
        self.failed_at(key, Instant::now());
    }

    /// The owner got in, so earlier mistakes no longer count.
    pub fn forget(&self, key: &K) {
        self.lock().remove(key);
    }

    fn lock(&self) -> MutexGuard<'_, HashMap<K, (Instant, u32)>> {
        self.failures.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn blocked_at(&self, key: &K, now: Instant) -> bool {
        self.lock().get(key).is_some_and(|(started, count)| {
            now.duration_since(*started) < self.window && *count >= self.most
        })
    }

    fn failed_at(&self, key: K, now: Instant) {
        let mut failures = self.lock();
        if failures.len() >= MAX_KEYS && !failures.contains_key(&key) {
            failures.retain(|_, (started, _)| now.duration_since(*started) < self.window);
            // Still full: forget the oldest, so a new key is always counted. One
            // that is blocked stays, or filling the table would unblock it.
            if failures.len() >= MAX_KEYS
                && let Some(oldest) = failures
                    .iter()
                    .min_by_key(|(_, (started, count))| (*count >= self.most, *started))
                    .map(|(key, _)| key.clone())
            {
                failures.remove(&oldest);
            }
        }
        let entry = failures.entry(key).or_insert((now, 0));
        if now.duration_since(entry.0) >= self.window {
            *entry = (now, 0);
        }
        entry.1 += 1;
    }
}

/// The client's address. A proxy on this machine (Caddy) reports the real one
/// as the last `X-Forwarded-For` entry, in a line of its own or after what the
/// client sent; any other peer is taken as it is, so a
/// remote client cannot choose its own address. An IPv6 customer owns a whole
/// /64 network, so that counts as one address.
pub fn source(extensions: &Extensions, headers: &HeaderMap) -> IpAddr {
    match address(extensions, headers).to_canonical() {
        IpAddr::V6(address) => IpAddr::V6((address.to_bits() >> 64 << 64).into()),
        address => address,
    }
}

fn address(extensions: &Extensions, headers: &HeaderMap) -> IpAddr {
    let peer = extensions
        .get::<ConnectInfo<SocketAddr>>()
        .map_or(IpAddr::V4(Ipv4Addr::LOCALHOST), |info| {
            info.0.ip().to_canonical()
        });
    if !peer.is_loopback() {
        return peer;
    }
    headers
        .get_all("x-forwarded-for")
        .iter()
        .next_back()
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.rsplit(',').next())
        .and_then(|value| value.trim().parse().ok())
        .unwrap_or(peer)
}

#[cfg(test)]
mod tests {
    use super::*;

    const ONE: IpAddr = IpAddr::V4(Ipv4Addr::new(192, 0, 2, 1));
    const TWO: IpAddr = IpAddr::V4(Ipv4Addr::new(192, 0, 2, 2));

    #[test]
    fn blocks_one_source_after_ten_failures_and_forgets_after_a_minute() {
        let limiter = Limiter::default();
        let start = Instant::now();
        for _ in 0..MAX_FAILURES {
            assert!(!limiter.blocked_at(&ONE, start));
            limiter.failed_at(ONE, start);
        }
        assert!(limiter.blocked_at(&ONE, start));
        assert!(!limiter.blocked_at(&TWO, start));
        assert!(!limiter.blocked_at(&ONE, start + Duration::from_secs(60)));
    }

    #[test]
    fn a_full_table_still_counts_somebody_new() {
        let limiter = Limiter::<usize>::new(Duration::from_secs(60));
        let start = Instant::now();
        for key in 0..MAX_KEYS {
            limiter.failed_at(key, start + Duration::from_millis(key as u64));
        }
        let now = start + Duration::from_secs(10);
        for _ in 0..MAX_FAILURES {
            limiter.failed_at(MAX_KEYS, now);
        }
        assert!(limiter.blocked_at(&MAX_KEYS, now));
        assert_eq!(limiter.lock().len(), MAX_KEYS);
        limiter.forget(&MAX_KEYS);
        assert!(!limiter.blocked_at(&MAX_KEYS, now));
    }

    #[test]
    fn only_a_local_proxy_can_name_the_source() {
        let mut headers = HeaderMap::new();
        headers.insert("x-forwarded-for", "10.0.0.9, 192.0.2.1".parse().unwrap());
        let mut extensions = Extensions::new();
        extensions.insert(ConnectInfo(SocketAddr::from(([127, 0, 0, 1], 9))));
        assert_eq!(source(&extensions, &headers), ONE);
        // Some proxies add a line and leave the one of the client.
        headers.insert("x-forwarded-for", "10.0.0.9".parse().unwrap());
        headers.append("x-forwarded-for", "192.0.2.1".parse().unwrap());
        assert_eq!(source(&extensions, &headers), ONE);
        extensions.insert(ConnectInfo(SocketAddr::from(([192, 0, 2, 2], 9))));
        assert_eq!(source(&extensions, &headers), TWO);
    }

    #[test]
    fn one_ipv6_network_counts_as_one_source() {
        let from = |address: &str| {
            let address: IpAddr = address.parse().unwrap();
            let mut extensions = Extensions::new();
            extensions.insert(ConnectInfo(SocketAddr::from((address, 9))));
            source(&extensions, &HeaderMap::new())
        };
        assert_eq!(from("2001:db8:1:2::1"), from("2001:db8:1:2:ffff::9"));
        assert_ne!(from("2001:db8:1:2::1"), from("2001:db8:1:3::1"));
        assert_eq!(from("::ffff:192.0.2.1"), ONE);
        // A proxy on this machine, as a socket for both kinds of address sees it.
        let mut extensions = Extensions::new();
        let proxy: IpAddr = "::ffff:127.0.0.1".parse().expect("address");
        extensions.insert(ConnectInfo(SocketAddr::from((proxy, 9))));
        let mut headers = HeaderMap::new();
        headers.insert("x-forwarded-for", "192.0.2.1".parse().expect("header"));
        assert_eq!(source(&extensions, &headers), ONE);
    }

    #[test]
    fn opening_sign_in_pages_has_its_own_higher_limit() {
        let limiter = Limiter::starts();
        for _ in 0..MAX_STARTS {
            assert!(!limiter.is_blocked(&ONE));
            limiter.failed(ONE);
        }
        assert!(limiter.is_blocked(&ONE) && !limiter.is_blocked(&TWO));
        limiter.refund(&ONE);
        assert!(!limiter.is_blocked(&ONE));
    }

    #[test]
    fn a_full_table_does_not_let_go_of_who_is_blocked() {
        let limiter = Limiter::<usize>::new(Duration::from_secs(60));
        let start = Instant::now();
        for _ in 0..MAX_FAILURES {
            limiter.failed_at(0, start);
        }
        for key in 1..MAX_KEYS + 100 {
            limiter.failed_at(key, start + Duration::from_millis(key as u64));
        }
        assert!(limiter.blocked_at(&0, start + Duration::from_secs(30)));
        assert_eq!(limiter.lock().len(), MAX_KEYS);
    }
}
