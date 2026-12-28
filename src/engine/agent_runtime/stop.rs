//! What a caller asks of a stop, and what the runtime can say about it.

use std::time::{Duration, Instant};

use crate::engine::error::EngineError;

/// What a graceful stop may take beyond its grace: the kill, the removal and
/// the lookup that confirms both.
pub const CONFIRM_BUDGET: Duration = Duration::from_secs(10);

/// The part of a short deadline that is kept back from the grace, so that
/// the kill and its confirmation still fit before the deadline.
const KILL_RESERVE: Duration = Duration::from_secs(2);

/// One stop: how long the agent gets to exit by itself, and one overall
/// deadline shared by every call the runtime makes for it (stop or kill,
/// removal, lookups). No call starts after that deadline.
///
/// When the runtime itself hangs, no code can promise "gone within N
/// seconds": the stop then answers [`StopOutcome::NotConfirmed`] at the
/// deadline, and the hung call is killed or abandoned.
#[derive(Debug, Clone)]
pub struct StopRequest {
    /// `None` is the runtime's own default.
    grace: Option<Duration>,
    /// `None` is the grace plus [`CONFIRM_BUDGET`], from when the stop begins.
    deadline: Option<Instant>,
}

impl StopRequest {
    /// Ask politely for the runtime's default grace, then kill. The deadline
    /// is that grace plus [`CONFIRM_BUDGET`], counted from each stop's begin.
    pub fn graceful() -> Self {
        Self {
            grace: None,
            deadline: None,
        }
    }

    /// Kill at once; the whole stop ends `budget` from now.
    pub fn kill(budget: Duration) -> Self {
        Self::with_grace(Duration::ZERO, budget)
    }

    /// Ask politely for `grace`, then kill; the whole stop, its grace
    /// included, ends `budget` from now. A zero grace kills at once.
    pub fn with_grace(grace: Duration, budget: Duration) -> Self {
        Self {
            grace: Some(grace),
            deadline: Some(Instant::now() + budget),
        }
    }

    /// The same stop, ending at `deadline` unless it already ends earlier.
    /// Several stops given one such request share the deadline.
    pub fn until(mut self, deadline: Instant) -> Self {
        self.deadline = Some(self.deadline.map_or(deadline, |own| own.min(deadline)));
        self
    }

    /// Start the clock for a runtime whose own grace is `default_grace`.
    pub(crate) fn begin(&self, default_grace: Duration) -> StopWindow {
        self.begin_at(Instant::now(), default_grace)
    }

    fn begin_at(&self, now: Instant, default_grace: Duration) -> StopWindow {
        let grace = self.grace.unwrap_or(default_grace);
        let deadline = self.deadline.unwrap_or(now + grace + CONFIRM_BUDGET);
        let left = deadline.saturating_duration_since(now);
        StopWindow {
            kill: grace.is_zero(),
            grace: grace.min(left - KILL_RESERVE.min(left / 2)),
            deadline,
        }
    }
}

/// One stop in progress: its effective grace and its fixed deadline.
#[derive(Debug, Clone, Copy)]
pub(crate) struct StopWindow {
    kill: bool,
    grace: Duration,
    deadline: Instant,
}

impl StopWindow {
    /// Whether the agent is killed without being asked to exit.
    pub(crate) fn is_kill(&self) -> bool {
        self.kill
    }

    /// The grace, cut where needed so that the kill fits the deadline.
    pub(crate) fn grace(&self) -> Duration {
        self.grace
    }

    pub(crate) fn deadline(&self) -> Instant {
        self.deadline
    }

    /// The timeout of a call that normally gets `normal`: never beyond the
    /// deadline. `None` once the deadline is reached: the call must not start.
    pub(crate) fn limit(&self, normal: Duration) -> Option<Duration> {
        let left = self.deadline.saturating_duration_since(Instant::now());
        (!left.is_zero()).then(|| normal.min(left))
    }
}

/// What the runtime could say about a stopped agent when the stop ended.
#[derive(Debug, Clone, PartialEq, Eq)]
#[must_use = "an agent whose stop is not confirmed may still be running"]
pub enum StopOutcome {
    /// The runtime confirmed that the agent's container no longer exists.
    /// One that was already gone counts.
    Gone,
    /// The container still exists, or the runtime did not answer in time.
    /// The agent may still be running.
    NotConfirmed { reason: String },
}

impl StopOutcome {
    /// For a caller to which "not confirmed" is a failed stop.
    pub fn into_result(self) -> Result<(), EngineError> {
        match self {
            Self::Gone => Ok(()),
            Self::NotConfirmed { reason } => Err(EngineError::Container(format!(
                "the stop was not confirmed: {reason}"
            ))),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const GRACE: Duration = Duration::from_secs(10);

    fn secs(n: u64) -> Duration {
        Duration::from_secs(n)
    }

    #[test]
    fn a_graceful_stop_takes_the_runtimes_grace_and_its_budget_from_its_begin() {
        let now = Instant::now() + secs(60);
        let window = StopRequest::graceful().begin_at(now, GRACE);
        assert!(!window.is_kill());
        assert_eq!(window.grace(), GRACE);
        assert_eq!(window.deadline(), now + GRACE + CONFIRM_BUDGET);
    }

    #[test]
    fn a_kill_has_no_grace_and_keeps_its_deadline_whenever_it_begins() {
        let request = StopRequest::kill(secs(2));
        let first = request.begin(GRACE);
        assert!(first.is_kill());
        assert_eq!(first.grace(), Duration::ZERO);
        let later = request.begin_at(Instant::now() + secs(1), GRACE);
        assert_eq!(first.deadline(), later.deadline());
        // Only a zero grace kills; a grace cut to nothing still asks first.
        assert!(!StopRequest::with_grace(GRACE, Duration::ZERO)
            .begin(GRACE)
            .is_kill());
    }

    #[test]
    fn a_short_deadline_cuts_the_grace_so_the_kill_still_fits() {
        let now = Instant::now();
        let grace = |left| {
            StopRequest::graceful()
                .until(now + left)
                .begin_at(now, GRACE)
                .grace()
        };
        assert_eq!(grace(secs(20)), GRACE);
        assert_eq!(grace(secs(12)), GRACE);
        assert_eq!(grace(secs(5)), secs(3));
        assert_eq!(grace(secs(2)), secs(1));
        assert_eq!(grace(Duration::ZERO), Duration::ZERO);
    }

    #[test]
    fn a_later_deadline_never_extends_a_stop() {
        let now = Instant::now();
        let request = StopRequest::graceful().until(now + secs(3));
        let deadline = |request: StopRequest| request.begin_at(now, GRACE).deadline();
        assert_eq!(
            deadline(request.clone().until(now + secs(9))),
            now + secs(3)
        );
        assert_eq!(deadline(request.until(now + secs(1))), now + secs(1));
    }

    #[test]
    fn a_call_gets_its_own_limit_or_what_is_left_and_none_after_the_deadline() {
        let window = StopRequest::kill(secs(60)).begin(GRACE);
        assert_eq!(window.limit(secs(10)), Some(secs(10)));
        let left = window.limit(secs(600)).unwrap();
        assert!(left <= secs(60) && left > secs(30), "{left:?}");
        let over = StopRequest::kill(Duration::ZERO).begin(GRACE);
        assert_eq!(over.limit(secs(10)), None);
    }

    #[test]
    fn only_a_confirmed_stop_is_a_success() {
        assert!(StopOutcome::Gone.into_result().is_ok());
        let error = StopOutcome::NotConfirmed {
            reason: "docker timed out".into(),
        }
        .into_result()
        .unwrap_err();
        assert!(error.to_string().contains("docker timed out"), "{error}");
    }
}
