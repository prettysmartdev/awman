//! Work-server device-flow poll pacing and expiry.
use std::time::{Duration, Instant};

/// Deadline and poll pacing for work-server device flow; no authority or store.
#[derive(Debug, Clone)]
pub struct PollSchedule {
    deadline: Instant,
    interval: Duration,
}
impl PollSchedule {
    pub fn new(ttl: Duration, interval: Duration) -> Self {
        Self {
            deadline: Instant::now() + ttl,
            interval: interval.max(Duration::from_millis(1)),
        }
    }
    pub fn expired(&self) -> bool {
        deadline_expired(Instant::now(), self.deadline)
    }
    pub fn interval(&self) -> Duration {
        poll_delay(self.interval, Duration::ZERO)
    }
    pub fn slow_down(&mut self) {
        self.interval = self.interval.saturating_add(Duration::from_secs(5));
    }
}

/// Common expiry boundary: the instant at the deadline is already expired.
pub fn deadline_expired<T: PartialOrd>(now: T, deadline: T) -> bool {
    now >= deadline
}
/// Time still owed before another device-flow poll is allowed.
pub fn poll_delay(interval: Duration, elapsed: Duration) -> Duration {
    interval.saturating_sub(elapsed)
}
