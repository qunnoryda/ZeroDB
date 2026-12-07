use std::collections::VecDeque;
use std::sync::Mutex;
use std::thread;
use std::time::{Duration, Instant};

#[derive(Debug)]
struct State {
    /// Timestamps of recent acquisitions, oldest first.
    hits: VecDeque<Instant>,
    /// Set by a 429/503 response: no acquisition before this instant.
    blocked_until: Option<Instant>,
}

/// Thread-safe sliding-window limiter: at most `max` acquisitions in any
/// `window`. `acquire` blocks the calling thread until a slot is free.
#[derive(Debug)]
pub struct RateLimiter {
    max: usize,
    window: Duration,
    state: Mutex<State>,
}

impl RateLimiter {
    /// Allow at most `max` requests per `window`.
    pub fn new(max: usize, window: Duration) -> Self {
        assert!(max > 0, "rate limiter needs max > 0");
        Self {
            max,
            window,
            state: Mutex::new(State {
                hits: VecDeque::new(),
                blocked_until: None,
            }),
        }
    }

    /// Block until a request slot is available, then take it.
    pub fn acquire(&self) {
        loop {
            match self.try_reserve() {
                None => return,
                Some(wait) => thread::sleep(wait),
            }
        }
    }

    /// Refuse all acquisitions for `d` (used after 429/503). Extends, never shortens.
    pub fn block_for(&self, d: Duration) {
        let mut st = self.lock();
        let until = Instant::now() + d;
        if st.blocked_until.is_none_or(|cur| cur < until) {
            st.blocked_until = Some(until);
        }
    }

    /// `None` when a slot was taken; `Some(wait)` when the caller must sleep first.
    fn try_reserve(&self) -> Option<Duration> {
        let mut st = self.lock();
        let now = Instant::now();

        if let Some(until) = st.blocked_until {
            if until > now {
                return Some(until - now);
            }
            st.blocked_until = None;
        }

        while let Some(&front) = st.hits.front() {
            if now.duration_since(front) >= self.window {
                st.hits.pop_front();
            } else {
                break;
            }
        }

        if st.hits.len() < self.max {
            st.hits.push_back(now);
            None
        } else {
            let front = *st.hits.front().expect("window is full, so front exists");
            Some((front + self.window).saturating_duration_since(now))
        }
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, State> {
        // A poisoned lock only means another thread panicked mid-update; the
        // state is still a valid queue, so keep going.
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }
}
