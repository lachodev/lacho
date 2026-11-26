//! The clock an app measures time with (`Instant`, Go's timers).
//!
//! It stops while the app sleeps and goes on from the same reading when the
//! app wakes, as a program's monotonic clock does across a suspended machine.
//! A clock that started again from zero on every wake would put every time
//! the program remembers in the future: timers set before the sleep would
//! wait for as long as the app had been up.

use std::sync::atomic::{AtomicI64, Ordering};
use std::sync::Arc;
use std::time::Instant;

#[derive(Clone)]
pub(crate) struct AppClock(Arc<Inner>);

struct Inner {
    since: Instant,
    /// Added to the time since `since`: the reading the app slept at.
    shift: AtomicI64,
}

impl AppClock {
    pub(crate) fn new() -> Self {
        Self(Arc::new(Inner {
            since: Instant::now(),
            shift: AtomicI64::new(0),
        }))
    }

    fn run(&self) -> i64 {
        self.0.since.elapsed().as_nanos().min(i64::MAX as u128) as i64
    }

    /// Nanoseconds on the app's clock.
    pub(crate) fn now(&self) -> u64 {
        self.run().saturating_add(self.0.shift.load(Ordering::Acquire)).max(0) as u64
    }

    /// Go on from `reading`, the clock's value in the image the app wakes from.
    pub(crate) fn resume_at(&self, reading: u64) {
        let reading = reading.min(i64::MAX as u64) as i64;
        self.0.shift.store(reading.saturating_sub(self.run()), Ordering::Release);
    }
}

impl wasmtime_wasi::HostMonotonicClock for AppClock {
    fn resolution(&self) -> u64 {
        1
    }

    fn now(&self) -> u64 {
        AppClock::now(self)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_woken_clock_goes_on_from_where_it_slept() {
        let before = AppClock::new();
        std::thread::sleep(std::time::Duration::from_millis(20));
        let slept_at = before.now();
        assert!(slept_at >= 20_000_000, "{slept_at}");

        // The app sleeps: its clock is gone. Time passes; a new one resumes.
        std::thread::sleep(std::time::Duration::from_millis(30));
        let after = AppClock::new();
        after.resume_at(slept_at);
        let woke_at = after.now();
        assert!(woke_at >= slept_at, "the clock went back: {woke_at} < {slept_at}");
        assert!(woke_at < slept_at + 25_000_000, "the sleep was counted: {woke_at} from {slept_at}");
        std::thread::sleep(std::time::Duration::from_millis(10));
        assert!(after.now() >= woke_at + 10_000_000);
    }
}
