//! Bounded fixed-window request counters shared by public API surfaces.
//!
//! Same policy as the dashboard, account and admin limiters: one counter per key that resets
//! after a fixed window, a hard cap on tracked keys (the entry closest to reset is evicted first),
//! and fail-closed behaviour when the lock is poisoned.

use std::{collections::HashMap, sync::Mutex};

use axum::http::HeaderMap;

/// The client address appended by the trusted reverse proxy (last `X-Forwarded-For` hop), as in
/// the other API limiters. Requests without it share the `unknown` bucket.
pub(crate) fn client_ip(headers: &HeaderMap) -> String {
    headers
        .get("x-forwarded-for")
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.rsplit(',').next())
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .unwrap_or("unknown")
        .to_owned()
}

struct Window {
    count: usize,
    reset: i64,
}

pub(crate) struct FixedWindowLimiter {
    max: usize,
    window_ms: i64,
    max_entries: usize,
    windows: Mutex<HashMap<String, Window>>,
}

impl FixedWindowLimiter {
    pub(crate) fn new(max: usize, window_ms: i64, max_entries: usize) -> Self {
        Self {
            max,
            window_ms,
            max_entries: max_entries.max(1),
            windows: Mutex::new(HashMap::new()),
        }
    }

    /// Counts one request for `key` at `now_ms` and returns `true` when it exceeds the budget.
    pub(crate) fn hit(&self, key: &str, now_ms: i64) -> bool {
        let Ok(mut windows) = self.windows.lock() else {
            return true;
        };
        windows.retain(|_, window| window.reset > now_ms);
        if !windows.contains_key(key)
            && windows.len() >= self.max_entries
            && let Some(oldest) = windows
                .iter()
                .min_by_key(|(_, window)| window.reset)
                .map(|(key, _)| key.clone())
        {
            windows.remove(&oldest);
        }
        let window = windows.entry(key.to_owned()).or_insert(Window {
            count: 0,
            reset: now_ms.saturating_add(self.window_ms),
        });
        window.count += 1;
        window.count > self.max
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn counts_per_key_and_resets_after_the_window() {
        let limiter = FixedWindowLimiter::new(2, 1_000, 16);
        assert!(!limiter.hit("a", 0));
        assert!(!limiter.hit("a", 10));
        assert!(limiter.hit("a", 20));
        assert!(!limiter.hit("b", 20), "keys are independent");
        assert!(!limiter.hit("a", 1_000), "a new window starts at reset");
    }

    #[test]
    fn tracked_keys_are_bounded() {
        let limiter = FixedWindowLimiter::new(1, 1_000, 2);
        assert!(!limiter.hit("a", 0));
        assert!(!limiter.hit("b", 1));
        assert!(!limiter.hit("c", 2));
        assert_eq!(limiter.windows.lock().unwrap().len(), 2);
        assert!(!limiter.windows.lock().unwrap().contains_key("a"));
    }
}
