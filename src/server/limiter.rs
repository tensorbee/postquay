//! A small in-memory limit on wrong codes and keys.
//!
//! Codes and keys are far too long to guess. The limit keeps a noisy or hostile
//! client from filling the write queue, and is counted per source address so
//! one client cannot lock out another.

use axum::extract::ConnectInfo;
use axum::http::{Extensions, HeaderMap};
use std::collections::HashMap;
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::sync::{Mutex, PoisonError};
use std::time::{Duration, Instant};

const WINDOW: Duration = Duration::from_secs(60);
const MAX_FAILURES: u32 = 10;
const MAX_SOURCES: usize = 4096;

#[derive(Default)]
pub struct Limiter {
    failures: Mutex<HashMap<IpAddr, (Instant, u32)>>,
}

impl Limiter {
    pub fn is_blocked(&self, source: IpAddr) -> bool {
        self.blocked_at(source, Instant::now())
    }

    pub fn failed(&self, source: IpAddr) {
        self.failed_at(source, Instant::now());
    }

    fn blocked_at(&self, source: IpAddr, now: Instant) -> bool {
        let failures = self.failures.lock().unwrap_or_else(PoisonError::into_inner);
        failures.get(&source).is_some_and(|(started, count)| {
            now.duration_since(*started) < WINDOW && *count >= MAX_FAILURES
        })
    }

    fn failed_at(&self, source: IpAddr, now: Instant) {
        let mut failures = self.failures.lock().unwrap_or_else(PoisonError::into_inner);
        if failures.len() >= MAX_SOURCES {
            failures.retain(|_, (started, _)| now.duration_since(*started) < WINDOW);
        }
        if failures.len() >= MAX_SOURCES && !failures.contains_key(&source) {
            return;
        }
        let entry = failures.entry(source).or_insert((now, 0));
        if now.duration_since(entry.0) >= WINDOW {
            *entry = (now, 0);
        }
        entry.1 += 1;
    }
}

/// The client's address. A proxy on this machine (Caddy) reports the real one
/// as the last `X-Forwarded-For` entry; any other peer is taken as it is, so a
/// remote client cannot choose its own address.
pub fn source(extensions: &Extensions, headers: &HeaderMap) -> IpAddr {
    let peer = extensions
        .get::<ConnectInfo<SocketAddr>>()
        .map_or(IpAddr::V4(Ipv4Addr::LOCALHOST), |info| info.0.ip());
    if !peer.is_loopback() {
        return peer;
    }
    headers
        .get("x-forwarded-for")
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
            assert!(!limiter.blocked_at(ONE, start));
            limiter.failed_at(ONE, start);
        }
        assert!(limiter.blocked_at(ONE, start));
        assert!(!limiter.blocked_at(TWO, start));
        assert!(!limiter.blocked_at(ONE, start + WINDOW));
    }

    #[test]
    fn only_a_local_proxy_can_name_the_source() {
        let mut headers = HeaderMap::new();
        headers.insert("x-forwarded-for", "10.0.0.9, 192.0.2.1".parse().unwrap());
        let mut extensions = Extensions::new();
        extensions.insert(ConnectInfo(SocketAddr::from(([127, 0, 0, 1], 9))));
        assert_eq!(source(&extensions, &headers), ONE);
        extensions.insert(ConnectInfo(SocketAddr::from(([192, 0, 2, 2], 9))));
        assert_eq!(source(&extensions, &headers), TWO);
    }
}
