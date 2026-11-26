//! `tokio::time::sleep` parks the guest until a host timer finishes.
//! The real Tokio timer wheel is never polled by this executor, so every
//! timer here (`sleep`, `timeout`, `interval`) is built on that host timer.

use std::fmt;
use std::future::Future;
use std::pin::Pin;
use std::task::{Context, Poll};
use lacho_platform_host::HostBytes;

// Tokio re-exports `std::time::Duration` here; tokio-stream and others name
// it as `tokio::time::Duration`.
pub use std::time::Duration;
pub use tokio_real::time::{Instant, MissedTickBehavior};

pub mod error {
    pub use tokio_real::time::error::Error;

    /// The future given to `timeout` did not finish in time.
    #[derive(Debug, PartialEq, Eq)]
    pub struct Elapsed(pub(crate) ());

    impl std::fmt::Display for Elapsed {
        fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            f.write_str("deadline has elapsed")
        }
    }

    impl std::error::Error for Elapsed {}

    impl From<Elapsed> for std::io::Error {
        fn from(_: Elapsed) -> std::io::Error {
            std::io::ErrorKind::TimedOut.into()
        }
    }
}

/// `future`, or an error when it has not finished after `duration`. The
/// deadline is a host timer, as `sleep` is: Tokio's own timer wheel is not
/// turned here, so its `timeout` would never fire.
pub fn timeout<F: std::future::IntoFuture>(duration: Duration, future: F) -> Timeout<F::IntoFuture> {
    Timeout {
        value: future.into_future(),
        delay: sleep(duration),
    }
}

pub fn timeout_at<F: std::future::IntoFuture>(deadline: Instant, future: F) -> Timeout<F::IntoFuture> {
    Timeout {
        value: future.into_future(),
        delay: sleep_until(deadline),
    }
}

#[derive(Debug)]
pub struct Timeout<T> {
    value: T,
    delay: Sleep,
}

impl<T> Timeout<T> {
    pub fn get_ref(&self) -> &T {
        &self.value
    }

    pub fn get_mut(&mut self) -> &mut T {
        &mut self.value
    }

    pub fn into_inner(self) -> T {
        self.value
    }
}

impl<T: Future> Future for Timeout<T> {
    type Output = Result<T::Output, error::Elapsed>;

    fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        // SAFETY: `value` is pinned with `self` and never moved out of it;
        // `delay` is `Unpin`.
        let this = unsafe { self.get_unchecked_mut() };
        let value = unsafe { Pin::new_unchecked(&mut this.value) };
        if let Poll::Ready(out) = value.poll(cx) {
            return Poll::Ready(Ok(out));
        }
        match Pin::new(&mut this.delay).poll(cx) {
            Poll::Ready(()) => Poll::Ready(Err(error::Elapsed(()))),
            Poll::Pending => Poll::Pending,
        }
    }
}

/// About thirty years from now: the deadline of a sleep too long to add to
/// the clock.
fn far_future() -> Instant {
    Instant::now() + Duration::from_secs(86400 * 365 * 30)
}

pub fn sleep(duration: Duration) -> Sleep {
    Sleep::until(Instant::now().checked_add(duration).unwrap_or_else(far_future))
}

pub fn sleep_until(deadline: Instant) -> Sleep {
    Sleep::until(deadline)
}

/// Waits until `deadline`. The time counts from when the sleep was made, not
/// from when it is first awaited: the host timer is started on the first
/// poll, for what is left by then.
///
/// An app can go to sleep while it waits here. The host timer does not
/// outlive that; the first poll after the wake starts another for what is
/// left on the app's clock, which stood still while the app slept.
pub struct Sleep {
    deadline: Instant,
    /// The wait asked for when the sleep was made. Whatever the clock says
    /// later, the sleep never waits longer than this from any poll.
    most: Duration,
    id: Option<i32>,
    done: bool,
}

impl Sleep {
    fn until(deadline: Instant) -> Self {
        Self {
            deadline,
            most: deadline.saturating_duration_since(Instant::now()),
            id: None,
            done: false,
        }
    }

    pub fn deadline(&self) -> Instant {
        self.deadline
    }

    pub fn reset(self: Pin<&mut Self>, deadline: Instant) {
        // Dropping the old value gives its host timer back.
        *self.get_mut() = Self::until(deadline);
    }

    pub fn is_elapsed(&self) -> bool {
        self.done
    }

    /// Milliseconds left, rounded up so the sleep never ends early.
    fn left(&self) -> i64 {
        let left = self.deadline.saturating_duration_since(Instant::now()).min(self.most);
        left.as_nanos().div_ceil(1_000_000).min(i64::MAX as u128) as i64
    }
}

/// A sleep dropped before it fired (the losing side of a `timeout` or a
/// `select!`) gives its host timer back.
impl Drop for Sleep {
    fn drop(&mut self) {
        if let Some(id) = self.id.take() {
            lacho_platform_host::job_drop(id);
        }
    }
}

impl fmt::Debug for Sleep {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Sleep")
            .field("deadline", &self.deadline)
            .field("done", &self.done)
            .finish()
    }
}

impl Future for Sleep {
    type Output = ();

    fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<()> {
        let this = self.get_mut();
        if this.done {
            return Poll::Ready(());
        }
        // A timer that ended is checked against the clock: the host does
        // not know a timer started before the app slept, and it ends its
        // longest timers after a day. Either way another is started for
        // what is left. A few rounds at most, so a clock that will not
        // agree with the timer cannot keep the task spinning.
        for _ in 0..3 {
            let id = match this.id {
                Some(id) => id,
                None => {
                    let ms = this.left();
                    if ms <= 0 {
                        break;
                    }
                    let Ok(id) = lacho_platform_host::timer(ms) else { break };
                    this.id = Some(id);
                    id
                }
            };
            crate::park::register(cx.waker());
            match lacho_platform_host::io_poll(id) {
                Ok(HostBytes::Pending(_)) => return Poll::Pending,
                Ok(HostBytes::Ready(_)) | Err(()) => this.id = None,
            }
        }
        if let Some(id) = this.id.take() {
            lacho_platform_host::job_drop(id);
        }
        this.done = true;
        Poll::Ready(())
    }
}

/// Ticks every `period`, the first tick at once. Tokio's own `Interval`
/// waits on its timer wheel, which is not turned here; this one waits on a
/// host timer and keeps Tokio's rules for late ticks.
pub fn interval(period: Duration) -> Interval {
    assert!(period > Duration::ZERO, "`period` must be non-zero.");
    interval_at(Instant::now(), period)
}

pub fn interval_at(start: Instant, period: Duration) -> Interval {
    assert!(period > Duration::ZERO, "`period` must be non-zero.");
    Interval {
        delay: Sleep::until(start),
        period,
        missed: MissedTickBehavior::default(),
    }
}

#[derive(Debug)]
pub struct Interval {
    /// The wait for the next tick; its deadline is when that tick is due.
    delay: Sleep,
    period: Duration,
    missed: MissedTickBehavior,
}

impl Interval {
    pub async fn tick(&mut self) -> Instant {
        std::future::poll_fn(|cx| self.poll_tick(cx)).await
    }

    pub fn poll_tick(&mut self, cx: &mut Context<'_>) -> Poll<Instant> {
        if Pin::new(&mut self.delay).poll(cx).is_pending() {
            return Poll::Pending;
        }
        let due = self.delay.deadline();
        let now = Instant::now();
        let on_time = due.checked_add(self.period).unwrap_or_else(far_future);
        // Tokio's rule: a tick more than 5 ms late was missed.
        let next = if now > due + Duration::from_millis(5) {
            match self.missed {
                MissedTickBehavior::Burst => on_time,
                MissedTickBehavior::Delay => now + self.period,
                MissedTickBehavior::Skip => {
                    let over = (now - due).as_nanos() % self.period.as_nanos();
                    now + self.period - Duration::from_nanos(over as u64)
                }
            }
        } else {
            on_time
        };
        self.delay = Sleep::until(next);
        Poll::Ready(due)
    }

    pub fn reset(&mut self) {
        self.delay = Sleep::until(Instant::now() + self.period);
    }

    pub fn reset_immediately(&mut self) {
        self.delay = Sleep::until(Instant::now());
    }

    pub fn reset_after(&mut self, after: Duration) {
        self.delay = Sleep::until(Instant::now().checked_add(after).unwrap_or_else(far_future));
    }

    pub fn reset_at(&mut self, deadline: Instant) {
        self.delay = Sleep::until(deadline);
    }

    pub fn missed_tick_behavior(&self) -> MissedTickBehavior {
        self.missed
    }

    pub fn set_missed_tick_behavior(&mut self, behavior: MissedTickBehavior) {
        self.missed = behavior;
    }

    pub fn period(&self) -> Duration {
        self.period
    }
}
