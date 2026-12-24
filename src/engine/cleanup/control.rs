//! Cancellation and deadlines for cleanup work.
//!
//! Cleanup runs blocking filesystem walks and runtime probes off the async
//! executor. A [`CleanupControl`] carries the command's cancellation and an
//! optional deadline into that work, which checks it between steps. Being
//! interrupted is never evidence about a candidate: an interrupted inventory
//! is an unavailable store, and an interrupted removal retains.

use std::future::Future;
use std::time::{Duration, Instant};

use tokio_util::sync::CancellationToken;

use crate::data::error::DataError;

/// Default bound for one runtime probe or one store inventory.
pub const DEFAULT_PROBE_TIMEOUT: Duration = Duration::from_secs(10);

/// Default bound for waiting on a producer's lock during removal.
pub const DEFAULT_LOCK_WAIT: Duration = Duration::from_secs(5);

/// Why cleanup work stopped early.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum Interrupted {
    #[error("cancelled")]
    Cancelled,
    #[error("timed out")]
    TimedOut,
}

/// Cancellation plus an optional deadline. Cheap to clone.
#[derive(Debug, Clone)]
pub struct CleanupControl {
    cancel: CancellationToken,
    deadline: Option<Instant>,
}

impl CleanupControl {
    /// Follows the command's cancellation, with no deadline.
    pub fn new(cancel: CancellationToken) -> Self {
        Self {
            cancel,
            deadline: None,
        }
    }

    /// Never cancelled and unbounded. For tests and synchronous callers.
    pub fn unbounded() -> Self {
        Self::new(CancellationToken::new())
    }

    /// The same cancellation with a deadline `timeout` from now. An earlier
    /// existing deadline is kept.
    pub fn with_timeout(&self, timeout: Duration) -> Self {
        let deadline = Instant::now() + timeout;
        Self {
            cancel: self.cancel.clone(),
            deadline: Some(self.deadline.map_or(deadline, |d| d.min(deadline))),
        }
    }

    pub fn is_cancelled(&self) -> bool {
        self.cancel.is_cancelled()
    }

    /// Time left before the deadline; `None` when unbounded.
    pub fn remaining(&self) -> Option<Duration> {
        self.deadline
            .map(|deadline| deadline.saturating_duration_since(Instant::now()))
    }

    /// `Err` once cancelled or past the deadline. Blocking work calls this
    /// between steps.
    pub fn check(&self) -> Result<(), Interrupted> {
        if self.cancel.is_cancelled() {
            return Err(Interrupted::Cancelled);
        }
        if self
            .deadline
            .is_some_and(|deadline| Instant::now() >= deadline)
        {
            return Err(Interrupted::TimedOut);
        }
        Ok(())
    }

    /// [`Self::check`] in the shape Layer 0 walkers and lock waits take.
    pub fn data_check(&self) -> impl FnMut() -> Result<(), DataError> + '_ {
        move || {
            self.check()
                .map_err(|interrupted| DataError::Other(interrupted.to_string()))
        }
    }

    /// Await `work`, giving up when cancelled or at the deadline. The work
    /// itself is not aborted; it must observe [`Self::check`].
    pub async fn bound<T>(&self, work: impl Future<Output = T>) -> Result<T, Interrupted> {
        let deadline = async {
            match self.remaining() {
                Some(left) => tokio::time::sleep(left).await,
                None => std::future::pending().await,
            }
        };
        tokio::select! {
            biased;
            _ = self.cancel.cancelled() => Err(Interrupted::Cancelled),
            _ = deadline => Err(Interrupted::TimedOut),
            value = work => Ok(value),
        }
    }
}
