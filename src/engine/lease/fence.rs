//! The run's side of a lease: an expiry, a one-way latch and a cancel token.

use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Duration;

use awman_time::{DateTime, Utc};
use tokio::sync::watch;
use tokio::time::Instant;
use tokio_util::sync::CancellationToken;

use super::LeaseClaim;

/// How often [`LeaseFence::ended`] compares the wall clock while it waits.
const WALL_CHECK: Duration = Duration::from_secs(1);

/// The deadline for a duration that the monotonic clock can't represent.
const FAR_FUTURE: Duration = Duration::from_secs(60 * 60 * 24 * 365);

type WallClock = Arc<dyn Fn() -> DateTime<Utc> + Send + Sync>;

/// Why a lease ended. The first reason stays.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FenceReason {
    /// Nobody renewed it in time.
    Expired,
    /// Someone else holds it now (a higher epoch, or `409 lease_lost`).
    Lost,
    /// Its owner gave it back.
    Released,
    /// The link to the work server was revoked.
    Revoked,
    /// What it covered was closed.
    Closed,
}

/// The lease has already ended, so it can't be renewed.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
#[error("the lease has ended: {0:?}")]
pub struct Fenced(pub FenceReason);

/// One lease, shared by everything that works under it. Clones share state.
///
/// **Ended and cancelled differ.** An ended ("fenced") lease is over for good:
/// its work stops, and neither events nor a result may leave the run. A
/// cancelled run stops too, but still owes its events and partial result.
/// Fencing always cancels; cancelling never fences.
///
/// **Two clocks, and the earlier one wins.** The monotonic deadline comes from
/// the duration given to [`renew`](Self::renew), so setting the wall clock back
/// can't prolong a lease. The wall-clock expiry is what a restart reads from
/// disk. It is also compared here, because the monotonic clock may stand still
/// while the machine sleeps: without that, a lease would outlive its expiry by
/// the length of the sleep. So a wall clock that jumps ahead can end a lease
/// early, but nothing ends it late.
///
/// Nothing expires by itself: an expiry is noticed by
/// [`may_report`](Self::may_report), by [`renew`](Self::renew), or by a task
/// that awaits [`ended`](Self::ended). Whoever creates a fence whose work must
/// stop on time runs such a task.
#[derive(Clone)]
pub struct LeaseFence {
    inner: Arc<Inner>,
}

struct Inner {
    claim: LeaseClaim,
    state: Mutex<State>,
    /// The wall-clock expiry. Changed only while `state` is locked.
    expires_at: watch::Sender<DateTime<Utc>>,
    fenced: CancellationToken,
    cancelled: CancellationToken,
    wall_clock: WallClock,
}

struct State {
    deadline: Instant,
    ended: Option<FenceReason>,
    cancel_reason: Option<String>,
}

impl LeaseFence {
    /// A lease that runs for `expires_in` from now. `wall_expiry` is the same
    /// moment on the wall clock.
    pub fn new(claim: LeaseClaim, expires_in: Duration, wall_expiry: DateTime<Utc>) -> Self {
        Self::with_wall_clock(claim, expires_in, wall_expiry, Arc::new(Utc::now))
    }

    fn with_wall_clock(
        claim: LeaseClaim,
        expires_in: Duration,
        wall_expiry: DateTime<Utc>,
        wall_clock: WallClock,
    ) -> Self {
        Self {
            inner: Arc::new(Inner {
                claim,
                state: Mutex::new(State {
                    deadline: deadline_in(expires_in),
                    ended: None,
                    cancel_reason: None,
                }),
                expires_at: watch::Sender::new(wall_expiry),
                fenced: CancellationToken::new(),
                cancelled: CancellationToken::new(),
                wall_clock,
            }),
        }
    }

    /// The owner and epoch this lease was granted to. They never change: a
    /// takeover fences this lease and creates another.
    pub fn claim(&self) -> &LeaseClaim {
        &self.inner.claim
    }

    pub fn owner(&self) -> &str {
        &self.inner.claim.owner
    }

    pub fn epoch(&self) -> u64 {
        self.inner.claim.epoch
    }

    /// Move the expiry to `expires_in` from now; `wall_expiry` is the same
    /// moment on the wall clock. Every source of renewal calls this. A lease
    /// that has ended or expired stays so: a late renewal never revives it.
    pub fn renew(&self, expires_in: Duration, wall_expiry: DateTime<Utc>) -> Result<(), Fenced> {
        let mut state = self.lock();
        if state.ended.is_none()
            && !self.is_due(&state)
            && !expires_in.is_zero()
            && wall_expiry > (self.inner.wall_clock)()
        {
            state.deadline = deadline_in(expires_in);
            self.inner.expires_at.send_replace(wall_expiry);
            return Ok(());
        }
        Err(Fenced(self.end(state, FenceReason::Expired)))
    }

    /// End the lease. Only the first reason is kept. When this returns, both
    /// tokens have fired.
    pub fn fence(&self, reason: FenceReason) {
        self.end(self.lock(), reason);
    }

    /// Why the lease ended; `None` while it is live. An expiry that nobody has
    /// noticed yet is noticed here.
    pub fn fence_reason(&self) -> Option<FenceReason> {
        self.live_deadline().err()
    }

    /// Whether an event or a result may still leave the run.
    pub fn may_report(&self) -> bool {
        self.live_deadline().is_ok()
    }

    /// Fires when the lease ended: no more events, results or credentials.
    pub fn fenced(&self) -> CancellationToken {
        self.inner.fenced.clone()
    }

    /// Fires when the run must stop, because the lease ended or because of an
    /// ordinary cancel. Cancelling this token is the same as
    /// [`cancel`](Self::cancel) without a reason.
    pub fn cancelled(&self) -> CancellationToken {
        self.inner.cancelled.clone()
    }

    /// Stop the run without ending the lease. The first reason given is kept.
    pub fn cancel(&self, reason: Option<String>) {
        {
            let mut state = self.lock();
            if state.cancel_reason.is_none() {
                state.cancel_reason = reason;
            }
        }
        self.inner.cancelled.cancel();
    }

    pub fn cancel_reason(&self) -> Option<String> {
        self.lock().cancel_reason.clone()
    }

    /// The wall-clock expiry from the last renewal, for records and restarts.
    pub fn expires_at(&self) -> DateTime<Utc> {
        *self.inner.expires_at.borrow()
    }

    /// Follows [`expires_at`](Self::expires_at) through renewals.
    pub fn expiry_watch(&self) -> watch::Receiver<DateTime<Utc>> {
        self.inner.expires_at.subscribe()
    }

    /// Wait until the lease ends, whatever ends it, and say why. While someone
    /// awaits this, an expiry fences on time; renewals move it.
    pub async fn ended(&self) -> FenceReason {
        let mut renewed = self.expiry_watch();
        loop {
            // Marked as seen before the deadline is read, so a renewal in
            // between wakes the wait below.
            renewed.mark_unchanged();
            let deadline = match self.live_deadline() {
                Ok(deadline) => deadline,
                Err(reason) => return reason,
            };
            tokio::select! {
                biased;
                _ = self.inner.fenced.cancelled() => {}
                _ = renewed.changed() => {}
                _ = tokio::time::sleep_until(deadline.min(Instant::now() + WALL_CHECK)) => {}
            }
        }
    }

    fn live_deadline(&self) -> Result<Instant, FenceReason> {
        let state = self.lock();
        if state.ended.is_none() && !self.is_due(&state) {
            return Ok(state.deadline);
        }
        Err(self.end(state, FenceReason::Expired))
    }

    fn is_due(&self, state: &State) -> bool {
        Instant::now() >= state.deadline || self.expires_at() <= (self.inner.wall_clock)()
    }

    /// Set the latch, then fire the tokens without holding the lock. Every
    /// caller fires them, also one that finds the latch already set.
    fn end(&self, mut state: MutexGuard<'_, State>, reason: FenceReason) -> FenceReason {
        let reason = *state.ended.get_or_insert(reason);
        drop(state);
        self.inner.fenced.cancel();
        self.inner.cancelled.cancel();
        reason
    }

    fn lock(&self) -> MutexGuard<'_, State> {
        self.inner.state.lock().unwrap_or_else(|p| p.into_inner())
    }
}

fn deadline_in(expires_in: Duration) -> Instant {
    let now = Instant::now();
    now.checked_add(expires_in).unwrap_or(now + FAR_FUTURE)
}

#[cfg(test)]
mod tests {
    use super::*;

    const TTL: Duration = Duration::from_secs(6);

    /// A lease on a wall clock that only the test moves.
    struct Fixture {
        fence: LeaseFence,
        wall: Arc<Mutex<DateTime<Utc>>>,
    }

    impl Fixture {
        fn new() -> Self {
            let start = DateTime::<Utc>::UNIX_EPOCH + awman_time::Duration::days(20_000);
            let wall = Arc::new(Mutex::new(start));
            let clock = wall.clone();
            Self {
                fence: LeaseFence::with_wall_clock(
                    LeaseClaim::new("runner-7", 12),
                    TTL,
                    start + TTL,
                    Arc::new(move || *clock.lock().unwrap()),
                ),
                wall,
            }
        }

        fn now(&self) -> DateTime<Utc> {
            *self.wall.lock().unwrap()
        }

        /// Set the wall clock only.
        fn jump(&self, by: awman_time::Duration) {
            *self.wall.lock().unwrap() += by;
        }

        /// Let time pass on both clocks.
        async fn pass(&self, by: Duration) {
            self.jump(awman_time::Duration::from_std(by).unwrap());
            tokio::time::advance(by).await;
        }

        fn renew(&self) -> Result<(), Fenced> {
            self.fence.renew(TTL, self.now() + TTL)
        }
    }

    #[tokio::test(start_paused = true)]
    async fn renewal_moves_both_expiries() {
        let f = Fixture::new();
        let mut watch = f.fence.expiry_watch();
        for _ in 0..3 {
            f.pass(TTL - Duration::from_millis(1)).await;
            f.renew().unwrap();
        }
        assert!(f.fence.may_report());
        assert_eq!(f.fence.expires_at(), f.now() + TTL);
        assert_eq!(*watch.borrow_and_update(), f.fence.expires_at());
        assert!(!f.fence.cancelled().is_cancelled());
        assert_eq!((f.fence.owner(), f.fence.epoch()), ("runner-7", 12));
    }

    #[tokio::test(start_paused = true)]
    async fn expiry_fences_and_a_late_renewal_does_not_revive_it() {
        let f = Fixture::new();
        f.pass(TTL).await;
        assert_eq!(f.renew(), Err(Fenced(FenceReason::Expired)));
        assert!(!f.fence.may_report());
        assert!(f.fence.fenced().is_cancelled());
        assert!(f.fence.cancelled().is_cancelled());
        assert_eq!(f.renew(), Err(Fenced(FenceReason::Expired)));
        assert_eq!(f.fence.fence_reason(), Some(FenceReason::Expired));
    }

    #[tokio::test(start_paused = true)]
    async fn waiting_for_the_end_follows_renewals_and_fences_at_the_deadline() {
        let f = Fixture::new();
        // The wall clock stands still, so only the monotonic deadline counts.
        let start = Instant::now();
        let waiting = tokio::spawn({
            let fence = f.fence.clone();
            async move { (fence.ended().await, Instant::now()) }
        });
        // Let the wait see the first deadline before it moves.
        tokio::task::yield_now().await;
        tokio::time::advance(Duration::from_millis(3500)).await;
        f.renew().unwrap();
        f.fence.fenced().cancelled().await;
        let (reason, at) = waiting.await.unwrap();
        assert_eq!(reason, FenceReason::Expired);
        let end = Duration::from_millis(3500) + TTL;
        assert!(at - start >= end && at - start < end + Duration::from_millis(5));
    }

    #[tokio::test(start_paused = true)]
    async fn a_shorter_renewal_wakes_the_wait() {
        let f = Fixture::new();
        let start = Instant::now();
        let (reason, ()) = tokio::join!(f.fence.ended(), async {
            let short = Duration::from_millis(100);
            f.fence.renew(short, f.now() + short).unwrap();
        });
        assert_eq!(reason, FenceReason::Expired);
        assert!(start.elapsed() < Duration::from_millis(200));
    }

    #[tokio::test(start_paused = true)]
    async fn takeover_release_and_close_end_the_lease_and_the_first_reason_stays() {
        for reason in [
            FenceReason::Lost,
            FenceReason::Released,
            FenceReason::Revoked,
            FenceReason::Closed,
        ] {
            let f = Fixture::new();
            let (ended, ()) = tokio::join!(f.fence.ended(), async { f.fence.fence(reason) });
            assert_eq!(ended, reason);
            f.fence.fence(FenceReason::Lost);
            f.pass(TTL).await;
            assert!(!f.fence.may_report(), "a late result is discarded");
            assert_eq!(f.renew(), Err(Fenced(reason)));
            assert_eq!(f.fence.fence_reason(), Some(reason));
            assert!(f.fence.fenced().is_cancelled());
            assert!(f.fence.cancelled().is_cancelled());
        }
    }

    #[tokio::test(start_paused = true)]
    async fn cancelling_is_not_fencing() {
        let f = Fixture::new();
        f.fence.cancelled().cancel();
        f.fence.cancel(Some("operator".into()));
        f.fence.cancel(Some("later".into()));
        assert_eq!(f.fence.cancel_reason().as_deref(), Some("operator"));
        assert!(!f.fence.fenced().is_cancelled());
        assert!(f.fence.may_report());
        f.renew().unwrap();
        assert_eq!(f.fence.fence_reason(), None);
    }

    #[tokio::test(start_paused = true)]
    async fn a_wall_clock_set_back_does_not_extend_a_lease() {
        let f = Fixture::new();
        f.jump(-awman_time::Duration::hours(1));
        tokio::time::advance(TTL).await;
        assert!(!f.fence.may_report());

        // Nor does it extend one renewed after the jump.
        let f = Fixture::new();
        f.jump(-awman_time::Duration::hours(1));
        f.renew().unwrap();
        f.jump(-awman_time::Duration::hours(1));
        tokio::time::advance(TTL).await;
        assert_eq!(f.fence.fence_reason(), Some(FenceReason::Expired));
    }

    #[tokio::test(start_paused = true)]
    async fn a_wall_clock_past_the_expiry_ends_the_lease_like_a_machine_sleep() {
        let f = Fixture::new();
        f.jump(awman_time::Duration::hours(1));
        assert_eq!(f.renew(), Err(Fenced(FenceReason::Expired)));

        // A wait that was already running notices it within one check.
        let f = Fixture::new();
        let start = Instant::now();
        let (reason, ()) = tokio::join!(f.fence.ended(), async {
            f.jump(awman_time::Duration::hours(1));
        });
        assert_eq!(reason, FenceReason::Expired);
        assert!(start.elapsed() <= WALL_CHECK + Duration::from_millis(5));
    }
}
