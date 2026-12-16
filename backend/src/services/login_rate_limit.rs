//! Simple in-memory brute-force protection for the login mutation.
//!
//! Tracks failed login attempts per (lowercased, trimmed) username/email in a sliding
//! window. Once a key accumulates `max_attempts` failures within `window`, further
//! attempts for that key are blocked until enough of them age out. A successful login
//! clears the key's history immediately.
//!
//! The keys are chosen by whoever is signing in, so the state is bounded (issue #63):
//!
//! * each key keeps at most `max_attempts` timestamps (the newest ones decide a block);
//! * idle keys whose failures have all aged out are swept on a timer and whenever the table
//!   is full;
//! * the table holds at most `max_keys` keys. When it is full after a sweep, the key idle the
//!   longest *that is not blocked* is evicted first, so flooding the table with made-up names
//!   cannot reset the throttle on an account under attack. Only when every key is blocked is
//!   the oldest blocked key evicted.
//!
//! This is intentionally process-local, in-memory state (no persistence, no
//! distributed coordination) - adequate as a first line of defense against naive
//! credential-stuffing/brute-force scripts, not a substitute for a real WAF/edge rate
//! limiter in a multi-instance deployment.

use std::collections::{HashMap, VecDeque};
use std::time::{Duration, Instant};

use parking_lot::Mutex;

/// Default policy: 10 failed attempts per 15-minute sliding window.
pub const DEFAULT_MAX_ATTEMPTS: usize = 10;
pub const DEFAULT_WINDOW: Duration = Duration::from_secs(15 * 60);
/// Default bound on tracked keys (about 1 MB of state at the worst).
pub const DEFAULT_MAX_KEYS: usize = 10_000;
/// Longest accepted key; longer input is truncated before it is stored.
const MAX_KEY_CHARS: usize = 320;

/// Message returned to the caller when a key is currently blocked. Deliberately generic
/// - it must not reveal whether the attempted username/email corresponds to a real user.
pub const RATE_LIMITED_MESSAGE: &str = "Too many attempts, try again later";

/// Whether an auth-layer error is a throttle/lockout rather than a credential mismatch.
/// `agql-auth` uses "throttled" / "locked"; this crate uses [`RATE_LIMITED_MESSAGE`].
pub fn is_rate_limit_message(detail: &str) -> bool {
    let lower = detail.to_ascii_lowercase();
    lower.contains("too many attempts")
        || lower.contains("throttled")
        || lower.contains("temporarily locked")
        || lower.contains("rate limited")
}

#[derive(Default)]
struct Entry {
    /// Newest last; never longer than `max_attempts`.
    failures: VecDeque<Instant>,
}

impl Entry {
    fn prune(&mut self, window: Duration, now: Instant) {
        while self
            .failures
            .front()
            .is_some_and(|at| now.duration_since(*at) >= window)
        {
            self.failures.pop_front();
        }
    }

    fn last_seen(&self) -> Option<Instant> {
        self.failures.back().copied()
    }
}

struct State {
    entries: HashMap<String, Entry>,
    last_sweep: Instant,
}

pub struct LoginRateLimiter {
    max_attempts: usize,
    window: Duration,
    max_keys: usize,
    state: Mutex<State>,
}

impl LoginRateLimiter {
    pub fn new(max_attempts: usize, window: Duration) -> Self {
        Self::with_capacity(max_attempts, window, DEFAULT_MAX_KEYS)
    }

    pub fn with_capacity(max_attempts: usize, window: Duration, max_keys: usize) -> Self {
        Self {
            max_attempts: max_attempts.max(1),
            window,
            max_keys: max_keys.max(1),
            state: Mutex::new(State {
                entries: HashMap::new(),
                last_sweep: Instant::now(),
            }),
        }
    }

    fn normalize(key: &str) -> String {
        key.trim()
            .chars()
            .take(MAX_KEY_CHARS)
            .collect::<String>()
            .to_ascii_lowercase()
    }

    /// Drop every key whose failures have all aged out.
    fn sweep(state: &mut State, window: Duration, now: Instant) {
        state.entries.retain(|_, entry| {
            entry.prune(window, now);
            !entry.failures.is_empty()
        });
        state.last_sweep = now;
    }

    fn sweep_if_due(&self, state: &mut State, now: Instant) {
        if now.duration_since(state.last_sweep) >= self.window {
            Self::sweep(state, self.window, now);
        }
    }

    /// Make room for one new key: sweep, then evict the longest-idle key that is not blocked,
    /// then (only if every key is blocked) the longest-idle blocked key.
    fn make_room(&self, state: &mut State, now: Instant) {
        if state.entries.len() < self.max_keys {
            return;
        }
        Self::sweep(state, self.window, now);
        while state.entries.len() >= self.max_keys {
            let max_attempts = self.max_attempts;
            let victim = state
                .entries
                .iter()
                .filter(|(_, entry)| entry.failures.len() < max_attempts)
                .min_by_key(|(_, entry)| entry.last_seen())
                .or_else(|| {
                    state
                        .entries
                        .iter()
                        .min_by_key(|(_, entry)| entry.last_seen())
                })
                .map(|(key, _)| key.clone());
            match victim {
                Some(key) => {
                    state.entries.remove(&key);
                }
                None => break,
            }
        }
    }

    /// Whether `key` currently has too many recorded failures within the window.
    pub fn is_blocked(&self, key: &str) -> bool {
        let key = Self::normalize(key);
        let now = Instant::now();
        let mut state = self.state.lock();
        self.sweep_if_due(&mut state, now);
        let Some(entry) = state.entries.get_mut(&key) else {
            return false;
        };
        entry.prune(self.window, now);
        let blocked = entry.failures.len() >= self.max_attempts;
        if entry.failures.is_empty() {
            state.entries.remove(&key);
        }
        blocked
    }

    /// Record a failed login attempt for `key`.
    pub fn record_failure(&self, key: &str) {
        let key = Self::normalize(key);
        let now = Instant::now();
        let mut state = self.state.lock();
        self.sweep_if_due(&mut state, now);
        if !state.entries.contains_key(&key) {
            self.make_room(&mut state, now);
        }
        let entry = state.entries.entry(key).or_default();
        entry.prune(self.window, now);
        entry.failures.push_back(now);
        while entry.failures.len() > self.max_attempts {
            entry.failures.pop_front();
        }
    }

    /// Clear recorded failures for `key` (called after a successful login).
    pub fn clear(&self, key: &str) {
        let key = Self::normalize(key);
        self.state.lock().entries.remove(&key);
    }

    /// Keys currently tracked, for tests and diagnostics.
    pub fn tracked_keys(&self) -> usize {
        self.state.lock().entries.len()
    }

    /// Timestamps currently held across every key, for tests and diagnostics.
    pub fn tracked_failures(&self) -> usize {
        self.state
            .lock()
            .entries
            .values()
            .map(|entry| entry.failures.len())
            .sum()
    }
}

impl Default for LoginRateLimiter {
    fn default() -> Self {
        Self::new(DEFAULT_MAX_ATTEMPTS, DEFAULT_WINDOW)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unknown_key_is_not_blocked() {
        let limiter = LoginRateLimiter::new(3, Duration::from_secs(60));
        assert!(!limiter.is_blocked("nobody@example.com"));
    }

    #[test]
    fn detects_throttle_and_lockout_messages() {
        assert!(is_rate_limit_message(RATE_LIMITED_MESSAGE));
        assert!(is_rate_limit_message(
            "authentication flow is temporarily throttled"
        ));
        assert!(is_rate_limit_message(
            "authentication flow is temporarily locked"
        ));
        assert!(!is_rate_limit_message("invalid credentials"));
        assert!(!is_rate_limit_message("user is disabled"));
    }

    #[test]
    fn blocks_after_reaching_max_attempts() {
        let limiter = LoginRateLimiter::new(3, Duration::from_secs(60));
        limiter.record_failure("user@example.com");
        assert!(!limiter.is_blocked("user@example.com"));
        limiter.record_failure("user@example.com");
        assert!(!limiter.is_blocked("user@example.com"));
        limiter.record_failure("user@example.com");
        assert!(limiter.is_blocked("user@example.com"));
    }

    #[test]
    fn successful_login_clears_recorded_failures() {
        let limiter = LoginRateLimiter::new(2, Duration::from_secs(60));
        limiter.record_failure("user@example.com");
        limiter.record_failure("user@example.com");
        assert!(limiter.is_blocked("user@example.com"));

        limiter.clear("user@example.com");
        assert!(!limiter.is_blocked("user@example.com"));
    }

    #[test]
    fn keys_are_normalized_by_case_and_whitespace() {
        let limiter = LoginRateLimiter::new(1, Duration::from_secs(60));
        limiter.record_failure("  User@Example.com  ");
        assert!(limiter.is_blocked("user@example.com"));
        assert!(limiter.is_blocked("USER@EXAMPLE.COM"));
    }

    #[test]
    fn distinct_keys_are_tracked_independently() {
        let limiter = LoginRateLimiter::new(1, Duration::from_secs(60));
        limiter.record_failure("alice@example.com");
        assert!(limiter.is_blocked("alice@example.com"));
        assert!(!limiter.is_blocked("bob@example.com"));
    }

    #[test]
    fn stale_attempts_outside_the_window_are_pruned() {
        let limiter = LoginRateLimiter::new(2, Duration::from_millis(30));
        limiter.record_failure("user@example.com");
        limiter.record_failure("user@example.com");
        assert!(limiter.is_blocked("user@example.com"));

        std::thread::sleep(Duration::from_millis(60));
        assert!(!limiter.is_blocked("user@example.com"));

        // A fresh failure after the window elapsed should not be immediately blocked.
        limiter.record_failure("user@example.com");
        assert!(!limiter.is_blocked("user@example.com"));
    }

    #[test]
    fn per_key_history_is_capped_at_max_attempts() {
        let limiter = LoginRateLimiter::new(3, Duration::from_secs(60));
        for _ in 0..1_000 {
            limiter.record_failure("user@example.com");
        }
        assert!(limiter.is_blocked("user@example.com"));
        assert_eq!(limiter.tracked_keys(), 1);
        assert_eq!(limiter.tracked_failures(), 3);
    }

    #[test]
    fn key_cardinality_is_bounded_and_blocked_keys_survive_a_flood() {
        let limiter = LoginRateLimiter::with_capacity(3, Duration::from_secs(60), 100);
        for _ in 0..3 {
            limiter.record_failure("target@example.com");
        }
        assert!(limiter.is_blocked("target@example.com"));
        // Deterministic flood of made-up names, far past the bound.
        for index in 0..10_000 {
            limiter.record_failure(&format!("random-{index}@example.com"));
            assert!(limiter.tracked_keys() <= 100);
        }
        assert!(limiter.tracked_failures() <= 100 * 3);
        assert!(
            limiter.is_blocked("target@example.com"),
            "flooding the table must not reset an account that is being throttled"
        );
    }

    #[test]
    fn idle_keys_are_swept_once_their_window_passes() {
        let limiter = LoginRateLimiter::with_capacity(3, Duration::from_millis(20), 1_000);
        for index in 0..50 {
            limiter.record_failure(&format!("idle-{index}"));
        }
        assert_eq!(limiter.tracked_keys(), 50);
        std::thread::sleep(Duration::from_millis(40));
        limiter.record_failure("fresh");
        assert_eq!(limiter.tracked_keys(), 1);
    }

    #[test]
    fn very_long_keys_are_truncated_before_they_are_stored() {
        let limiter = LoginRateLimiter::new(1, Duration::from_secs(60));
        let long = "a".repeat(100_000);
        limiter.record_failure(&long);
        assert!(limiter.is_blocked(&long));
        assert_eq!(limiter.tracked_keys(), 1);
    }
}
