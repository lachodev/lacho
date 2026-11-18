//! `tokio::time::sleep` parks the guest until a host timer finishes.
//! The real Tokio timer wheel is never polled by this executor.

use std::fmt;
use std::future::Future;
use std::pin::Pin;
use std::task::{Context, Poll};
use lacho_platform_host::HostBytes;

// Tokio re-exports `std::time::Duration` here; tokio-stream and others name
// it as `tokio::time::Duration`.
pub use std::time::Duration;
pub use tokio_real::time::{
    error, interval, interval_at, timeout, timeout_at, Instant, Interval, MissedTickBehavior,
    Timeout,
};

pub fn sleep(duration: Duration) -> Sleep {
    Sleep::from_millis(duration.as_millis())
}

pub fn sleep_until(deadline: Instant) -> Sleep {
    Sleep::from_millis(deadline.saturating_duration_since(Instant::now()).as_millis())
}

pub struct Sleep {
    ms: i64,
    id: Option<i32>,
}

impl Sleep {
    fn from_millis(ms: u128) -> Self {
        Self {
            ms: ms.min(i64::MAX as u128) as i64,
            id: None,
        }
    }

    pub fn reset(self: Pin<&mut Self>, deadline: Instant) {
        let this = self.get_mut();
        *this = Self::from_millis(deadline.saturating_duration_since(Instant::now()).as_millis());
    }
}

impl fmt::Debug for Sleep {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Sleep").field("ms", &self.ms).finish()
    }
}

impl Future for Sleep {
    type Output = ();

    fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<()> {
        let this = self.get_mut();
        if this.ms <= 0 {
            return Poll::Ready(());
        }
        if this.id.is_none() {
            match lacho_platform_host::timer(this.ms) {
                Ok(id) => this.id = Some(id),
                Err(()) => return Poll::Ready(()),
            }
        }
        let id = this.id.expect("timer");
        crate::park::register(cx.waker());
        match lacho_platform_host::io_poll(id) {
            Ok(HostBytes::Ready(_)) => Poll::Ready(()),
            Ok(HostBytes::Pending(_)) => Poll::Pending,
            Err(()) => Poll::Ready(()),
        }
    }
}
