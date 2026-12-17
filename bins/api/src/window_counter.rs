//! Fixed-window request counter (PAG-2 W1, created here per
//! ACC-20): windows are kept oldest first so expired ones drop
//! off the front; a key that finds the table full shares a
//! coarser-network window (IPv6 /48, IPv4 /24) so one network's
//! flood cannot throttle callers elsewhere; only a flood that
//! also fills the coarse table shares the one overflow window.
//! TS source: apps/api/src/http/window-counter.ts.

use std::collections::{HashMap, VecDeque};
use std::net::IpAddr;
use std::sync::Mutex;
use std::time::{Duration, Instant};

const MAX_TRACKED_KEYS: usize = 10_000;
const OVERFLOW_KEY: &str = "\0overflow";

#[derive(Clone, Copy)]
struct Window {
    start: Instant,
    count: u32,
}

/// One table of windows plus its insertion order, for sweeping
/// expired windows off the front.
#[derive(Default)]
struct Table {
    order: VecDeque<String>,
    windows: HashMap<String, Window>,
}

impl Table {
    fn sweep(&mut self, at: Instant, window: Duration) {
        while let Some(key) = self.order.front().cloned() {
            let expired = self
                .windows
                .get(&key)
                .is_some_and(|w| at.duration_since(w.start) >= window);
            if !expired {
                break;
            }
            self.order.pop_front();
            self.windows.remove(&key);
        }
    }

    fn count(&mut self, key: &str, at: Instant) -> u32 {
        if let Some(window) = self.windows.get_mut(key) {
            window.count += 1;
            return window.count;
        }
        self.order.push_back(key.to_string());
        self.windows.insert(
            key.to_string(),
            Window {
                start: at,
                count: 1,
            },
        );
        1
    }

    fn contains(&self, key: &str) -> bool {
        self.windows.contains_key(key)
    }

    fn len(&self) -> usize {
        self.windows.len()
    }
}

/// A fixed-window counter per key (ACC-20 C1/PAG-2 K4).
pub(crate) struct WindowCounter {
    window: Duration,
    now: fn() -> Instant,
    tables: Mutex<(Table, Table)>,
}

impl WindowCounter {
    pub(crate) fn new(window: Duration) -> Self {
        Self::with_clock(window, Instant::now)
    }

    fn with_clock(window: Duration, now: fn() -> Instant) -> Self {
        Self {
            window,
            now,
            tables: Mutex::new((Table::default(), Table::default())),
        }
    }

    /// Count one request for `key` in the current window.
    pub(crate) fn count(&self, key: &str) -> u32 {
        let at = (self.now)();
        let (windows, coarse) = &mut *self.tables.lock().unwrap();
        windows.sweep(at, self.window);
        coarse.sweep(at, self.window);
        if windows.contains(key) || windows.len() < MAX_TRACKED_KEYS {
            return windows.count(key, at);
        }
        let shared = coarse_key(key);
        if coarse.contains(&shared) || coarse.len() < MAX_TRACKED_KEYS {
            coarse.count(&shared, at)
        } else {
            coarse.count(OVERFLOW_KEY, at)
        }
    }
}

/// What a caller past a full table is counted against: its
/// IPv6 /48 or IPv4 /24.
fn coarse_key(key: &str) -> String {
    let Some(ip) = key.strip_prefix("ip:") else {
        return OVERFLOW_KEY.to_string();
    };
    if let Some(head) = ip.strip_suffix("::/64") {
        let first_three: Vec<&str> = head.split(':').take(3).collect();
        return format!("ip:{}::/48", first_three.join(":"));
    }
    let octets: Vec<&str> = ip.split('.').collect();
    if octets.len() == 4 {
        return format!("ip:{}.{}.{}", octets[0], octets[1], octets[2]);
    }
    OVERFLOW_KEY.to_string()
}

/// What a per-address throttle counts against: an IPv6 caller's
/// /64 (one host can hold a whole /64), any other address as
/// itself, and a missing address as `unknown`.
pub(crate) fn throttle_key(ip: Option<IpAddr>) -> String {
    match ip {
        Some(IpAddr::V6(addr)) => {
            let prefix: Vec<String> = addr
                .segments()
                .iter()
                .take(4)
                .map(|group| format!("{group:x}"))
                .collect();
            format!("ip:{}::/64", prefix.join(":"))
        }
        Some(IpAddr::V4(addr)) => format!("ip:{addr}"),
        None => "ip:unknown".to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::Ipv6Addr;
    use std::sync::atomic::{AtomicU64, Ordering};

    static NOW_MS: AtomicU64 = AtomicU64::new(0);
    static BASE: std::sync::OnceLock<Instant> = std::sync::OnceLock::new();

    fn fake_now() -> Instant {
        *BASE.get_or_init(Instant::now) + Duration::from_millis(NOW_MS.load(Ordering::SeqCst))
    }

    fn counter() -> WindowCounter {
        WindowCounter::with_clock(Duration::from_secs(60), fake_now)
    }

    #[test]
    fn counts_windows_sweeps_and_shares_coarse() {
        NOW_MS.store(0, Ordering::SeqCst);
        let counter = counter();
        assert_eq!(counter.count("ip:1.2.3.4"), 1);
        assert_eq!(counter.count("ip:1.2.3.4"), 2);
        assert_eq!(counter.count("ip:9.9.9.9"), 1);
        NOW_MS.store(59_999, Ordering::SeqCst);
        assert_eq!(counter.count("ip:1.2.3.4"), 3);
        NOW_MS.store(60_000, Ordering::SeqCst);
        assert_eq!(counter.count("ip:1.2.3.4"), 1, "window expired at 60s");
        NOW_MS.store(0, Ordering::SeqCst);
        let counter = WindowCounter::with_clock(Duration::from_secs(60), fake_now);
        for i in 0..MAX_TRACKED_KEYS {
            counter.count(&format!("ip:10.0.{i}.1"));
        }
        // Full: a new IPv4 key shares its /24.
        assert_eq!(counter.count("ip:10.9.9.9"), 1);
        assert_eq!(counter.count("ip:10.9.9.10"), 2);
        NOW_MS.store(61_000, Ordering::SeqCst);
        assert_eq!(
            counter.count("ip:10.9.9.11"),
            1,
            "swept windows freed the table"
        );
    }

    #[test]
    fn coarse_keys_group_networks() {
        assert_eq!(coarse_key("ip:192.168.1.77"), "ip:192.168.1");
        assert_eq!(coarse_key("ip:2001:db8:1:2::/64"), "ip:2001:db8:1::/48");
        assert_eq!(coarse_key("ip:unknown"), OVERFLOW_KEY);
        assert_eq!(coarse_key("other"), OVERFLOW_KEY);
    }

    #[test]
    fn throttle_keys() {
        assert_eq!(throttle_key(None), "ip:unknown");
        assert_eq!(
            throttle_key(Some("203.0.113.9".parse().unwrap())),
            "ip:203.0.113.9"
        );
        assert_eq!(
            throttle_key(Some(IpAddr::V6(
                "2001:0db8:0001:0002:3:4:5:6".parse::<Ipv6Addr>().unwrap()
            ))),
            "ip:2001:db8:1:2::/64"
        );
        assert_eq!(
            throttle_key(Some(IpAddr::V6("fe80::1".parse::<Ipv6Addr>().unwrap()))),
            "ip:fe80:0:0:0::/64"
        );
        assert_eq!(
            throttle_key(Some(IpAddr::V6(
                "::ffff:192.0.2.1".parse::<Ipv6Addr>().unwrap()
            ))),
            "ip:0:0:0:0::/64"
        );
    }
}
