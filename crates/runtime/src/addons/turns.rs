//! Whose turn it is among one engine's threads.
//!
//! An engine built without threads (SQLite) has one heap and one libc, so
//! only one of its threads may run engine code at a time. Each thread enters
//! here before it calls into the engine and leaves when the call returns;
//! inside a long call the engine yields (`lacho_host.engine_yield`), which
//! hands the turn to the thread that has waited longest. A slow query then
//! shares the engine with the others instead of holding them up.

use std::collections::VecDeque;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex};

#[derive(Default)]
struct State {
    running: bool,
    /// Tickets of the threads waiting for a turn, oldest first.
    queue: VecDeque<u64>,
    next_ticket: u64,
}

#[derive(Default)]
pub(crate) struct Turns {
    state: Mutex<State>,
    changed: Condvar,
    /// Threads in `queue`, readable without the lock (the yield fast path).
    waiting: AtomicUsize,
}

/// The turn, held until dropped.
pub(crate) struct Turn(Arc<Turns>);

impl Turns {
    pub(crate) fn new() -> Arc<Self> {
        Arc::new(Self::default())
    }

    /// Wait for a turn, behind every thread already waiting.
    pub(crate) fn enter(self: &Arc<Self>) -> Turn {
        self.take();
        Turn(Arc::clone(self))
    }

    fn take(&self) {
        let mut s = self.state.lock().unwrap_or_else(|e| e.into_inner());
        if !s.running && s.queue.is_empty() {
            s.running = true;
            return;
        }
        let ticket = s.next_ticket;
        s.next_ticket += 1;
        s.queue.push_back(ticket);
        self.waiting.fetch_add(1, Ordering::Release);
        while s.running || s.queue.front() != Some(&ticket) {
            s = self.changed.wait(s).unwrap_or_else(|e| e.into_inner());
        }
        s.queue.pop_front();
        self.waiting.fetch_sub(1, Ordering::Release);
        s.running = true;
    }

    fn give(&self) {
        self.state.lock().unwrap_or_else(|e| e.into_inner()).running = false;
        self.changed.notify_all();
    }

    /// From the running thread: stop running while `f` sleeps, then wait for
    /// a turn again.
    pub(crate) fn away<R>(&self, f: impl FnOnce() -> R) -> R {
        self.give();
        let out = f();
        self.take();
        out
    }

    /// Some thread waits for a turn.
    pub(crate) fn someone_waits(&self) -> bool {
        self.waiting.load(Ordering::Acquire) != 0
    }

    /// From the running thread: let the waiting threads run, then go on.
    /// Returns at once when no thread waits.
    pub(crate) fn yield_now(&self) {
        if !self.someone_waits() {
            return;
        }
        self.give();
        self.take();
    }
}

impl Drop for Turn {
    fn drop(&mut self) {
        self.0.give();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_yield_hands_the_turn_to_the_waiting_thread() {
        let turns = Turns::new();
        let order = Arc::new(Mutex::new(Vec::new()));
        let first = turns.enter();
        let waiter = {
            let (turns, order) = (Arc::clone(&turns), Arc::clone(&order));
            std::thread::spawn(move || {
                let _turn = turns.enter();
                order.lock().unwrap().push("waiter");
            })
        };
        while turns.waiting.load(Ordering::Acquire) == 0 {
            std::thread::yield_now();
        }
        order.lock().unwrap().push("before yield");
        turns.yield_now();
        order.lock().unwrap().push("after yield");
        drop(first);
        waiter.join().unwrap();
        assert_eq!(*order.lock().unwrap(), ["before yield", "waiter", "after yield"]);
    }

    #[test]
    fn a_yield_with_nobody_waiting_keeps_the_turn() {
        let turns = Turns::new();
        let _turn = turns.enter();
        turns.yield_now();
        assert!(turns.state.lock().unwrap().running);
    }
}
