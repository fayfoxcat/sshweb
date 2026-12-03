//! Per-IP sliding-window rate limiting for the authentication endpoints.
//!
//! The page access password is the single credential guarding a host shell, so
//! online brute-force must be throttled (安全审查 M1). Attempts are recorded
//! per source IP; once too many accumulate inside a window, further attempts
//! are rejected until the window slides clear. A successful login clears the
//! IP's history.

use std::collections::HashMap;
use std::net::IpAddr;
use std::time::{Duration, Instant};

use parking_lot::Mutex;

/// Max failed auth attempts per IP inside the window before blocking.
pub const AUTH_MAX_FAILURES: usize = 10;
/// The sliding window for auth failures (15 minutes).
pub const AUTH_WINDOW: Duration = Duration::from_secs(15 * 60);

/// A sliding-window failure counter keyed by client IP.
pub struct RateLimiter {
    inner: Mutex<HashMap<IpAddr, Vec<Instant>>>,
    max_failures: usize,
    window: Duration,
}

impl Default for RateLimiter {
    fn default() -> Self {
        Self::new(AUTH_MAX_FAILURES, AUTH_WINDOW)
    }
}

impl RateLimiter {
    /// Create a limiter with an explicit budget (the tests use a tiny window).
    pub fn new(max_failures: usize, window: Duration) -> Self {
        Self {
            inner: Mutex::new(HashMap::new()),
            max_failures,
            window,
        }
    }

    /// Whether the IP has exceeded the failure budget inside the window.
    ///
    /// Read-only observation, used by the tests: the authentication handlers
    /// must go through [`Self::try_acquire`], because a check separate from the
    /// recording lets concurrent requests all pass (安全审查 M1).
    #[cfg(test)]
    pub fn is_blocked(&self, ip: IpAddr) -> bool {
        let mut map = self.inner.lock();
        prune(&mut map, self.window);
        map.get(&ip)
            .map(|failures| failures.len() >= self.max_failures)
            .unwrap_or(false)
    }

    /// Claim one attempt slot for `ip`, returning `false` when the budget is
    /// already exhausted.
    ///
    /// This is the atomic form of "check [`Self::is_blocked`], then
    /// [`Self::record_failure`]": the check and the recording happen under the
    /// same lock, so N concurrent requests cannot all observe "under budget"
    /// and pass (the previous split protocol let a burst through — the 10
    /// attempts / 15 minutes budget only stopped *sequential* guessing).
    ///
    /// The attempt is charged up front, exactly once per request; the caller
    /// must **not** record a failure again when the password is wrong.
    pub fn try_acquire(&self, ip: IpAddr) -> bool {
        let mut map = self.inner.lock();
        prune(&mut map, self.window);
        let failures = map.entry(ip).or_default();
        if failures.len() >= self.max_failures {
            return false;
        }
        failures.push(Instant::now());
        true
    }

    /// Number of attempts currently charged to `ip` inside the window (tests
    /// and diagnostics; the auth handlers only use
    /// [`Self::try_acquire`] / [`Self::clear`]).
    #[cfg(test)]
    fn attempts(&self, ip: IpAddr) -> usize {
        let mut map = self.inner.lock();
        prune(&mut map, self.window);
        map.get(&ip).map(|f| f.len()).unwrap_or(0)
    }

    /// Clear the IP's failure history (on a successful login).
    pub fn clear(&self, ip: IpAddr) {
        self.inner.lock().remove(&ip);
    }
}

/// Drop entries older than the window, and empty buckets.
fn prune(map: &mut HashMap<IpAddr, Vec<Instant>>, window: Duration) {
    let cutoff = Instant::now() - window;
    map.retain(|_, failures| {
        failures.retain(|t| *t > cutoff);
        !failures.is_empty()
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ip(last: u8) -> IpAddr {
        IpAddr::from([10, 0, 0, last])
    }

    /// The whole point of `try_acquire`: a burst of concurrent requests can
    /// only ever get `max_failures` slots, not one per request. Racing threads
    /// that all passed a separate `is_blocked()` check would be a brute-force
    /// bypass.
    #[test]
    fn try_acquire_rejects_a_concurrent_burst_at_the_budget() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        use std::sync::Arc;

        let limiter = Arc::new(RateLimiter::new(10, AUTH_WINDOW));
        let admitted = Arc::new(AtomicUsize::new(0));
        let mut handles = Vec::new();
        for _ in 0..64 {
            let limiter = Arc::clone(&limiter);
            let admitted = Arc::clone(&admitted);
            handles.push(std::thread::spawn(move || {
                if limiter.try_acquire(ip(1)) {
                    admitted.fetch_add(1, Ordering::SeqCst);
                }
            }));
        }
        for handle in handles {
            handle.join().unwrap();
        }
        assert_eq!(
            admitted.load(Ordering::SeqCst),
            10,
            "a 64-thread burst must be cut off at the budget of 10"
        );
        assert!(limiter.is_blocked(ip(1)));
        assert_eq!(limiter.attempts(ip(1)), 10, "no attempt is double-counted");
    }

    /// A successful login hands the budget back; the next attempts are allowed
    /// again.
    #[test]
    fn clear_resets_the_budget() {
        let limiter = RateLimiter::new(3, AUTH_WINDOW);
        assert!(limiter.try_acquire(ip(2)));
        assert!(limiter.try_acquire(ip(2)));
        assert!(limiter.try_acquire(ip(2)));
        assert!(!limiter.try_acquire(ip(2)), "the budget is spent");
        limiter.clear(ip(2));
        assert!(limiter.try_acquire(ip(2)));
        assert!(!limiter.is_blocked(ip(2)));
    }

    /// The window actually slides: attempts older than it stop counting.
    #[test]
    fn the_window_slides() {
        let limiter = RateLimiter::new(2, Duration::from_millis(50));
        assert!(limiter.try_acquire(ip(3)));
        assert!(limiter.try_acquire(ip(3)));
        assert!(!limiter.try_acquire(ip(3)));
        std::thread::sleep(Duration::from_millis(80));
        assert!(limiter.try_acquire(ip(3)), "the old attempts expired");
    }

    /// Budgets are per IP, so one noisy client cannot lock everybody else out.
    #[test]
    fn budgets_are_per_ip() {
        let limiter = RateLimiter::new(1, AUTH_WINDOW);
        assert!(limiter.try_acquire(ip(4)));
        assert!(!limiter.try_acquire(ip(4)));
        assert!(limiter.try_acquire(ip(5)));
    }
}
