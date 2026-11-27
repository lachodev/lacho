//! Threads that run guest operations off the guest, and a timer for `OP_SLEEP`.
//!
//! Operations block (egress, addon calls), so each one gets a worker. Workers
//! are reused and exit after sitting idle; the pool grows up to a cap.

use std::cmp::Reverse;
use std::collections::{BinaryHeap, HashMap, VecDeque};
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex, OnceLock};
use std::thread;
use std::time::{Duration, Instant};

pub(crate) type Job = Box<dyn FnOnce() + Send + 'static>;

const MAX_THREADS: usize = 512;
const IDLE_EXIT: Duration = Duration::from_secs(30);

#[derive(Clone)]
pub(crate) struct Workers {
    pool: Arc<Pool>,
    timer: Arc<Timer>,
}

struct Pool {
    state: Mutex<PoolState>,
    ready: Condvar,
    threads: AtomicUsize,
}

#[derive(Default)]
struct PoolState {
    jobs: VecDeque<Job>,
    idle: usize,
}

struct Timer {
    state: Mutex<TimerState>,
    changed: Condvar,
}

#[derive(Default)]
struct TimerState {
    due: BinaryHeap<Reverse<(Instant, u64)>>,
    jobs: HashMap<u64, Job>,
    seq: u64,
    running: bool,
}

impl Workers {
    /// One pool for the process: sqlite, files, egress, and timers share it.
    /// A thousand apps do not each spawn a thread per query.
    pub(crate) fn shared() -> Self {
        static POOL: OnceLock<Workers> = OnceLock::new();
        POOL.get_or_init(Workers::new).clone()
    }

    pub(crate) fn new() -> Self {
        Self {
            pool: Arc::new(Pool {
                state: Mutex::new(PoolState::default()),
                ready: Condvar::new(),
                threads: AtomicUsize::new(0),
            }),
            timer: Arc::new(Timer {
                state: Mutex::new(TimerState::default()),
                changed: Condvar::new(),
            }),
        }
    }

    pub(crate) fn spawn(&self, job: Job) {
        let grow = {
            let mut s = self.pool.state.lock().expect("worker pool poisoned");
            s.jobs.push_back(job);
            s.jobs.len() > s.idle
        };
        if grow && self.pool.threads.load(Ordering::Acquire) < MAX_THREADS {
            self.pool.threads.fetch_add(1, Ordering::AcqRel);
            let pool = Arc::clone(&self.pool);
            let started = thread::Builder::new()
                .name("lacho-op".into())
                .spawn(move || work(pool));
            if started.is_err() {
                self.pool.threads.fetch_sub(1, Ordering::AcqRel);
            }
        }
        self.pool.ready.notify_one();
    }

    /// Run `job` on a worker once `delay` has passed.
    pub(crate) fn after(&self, delay: Duration, job: Job) {
        let start_thread = {
            let mut s = self.timer.state.lock().expect("timer poisoned");
            s.seq += 1;
            let id = s.seq;
            s.due.push(Reverse((Instant::now() + delay, id)));
            s.jobs.insert(id, job);
            !std::mem::replace(&mut s.running, true)
        };
        if start_thread {
            let timer = Arc::clone(&self.timer);
            let workers = self.clone();
            let started = thread::Builder::new()
                .name("lacho-timer".into())
                .spawn(move || tick(timer, workers));
            if started.is_err() {
                self.timer.state.lock().expect("timer poisoned").running = false;
            }
        }
        self.timer.changed.notify_one();
    }
}

fn work(pool: Arc<Pool>) {
    loop {
        let job = {
            let mut s = pool.state.lock().expect("worker pool poisoned");
            loop {
                if let Some(job) = s.jobs.pop_front() {
                    break Some(job);
                }
                s.idle += 1;
                let (guard, wait) = pool
                    .ready
                    .wait_timeout(s, IDLE_EXIT)
                    .expect("worker pool poisoned");
                s = guard;
                s.idle -= 1;
                if wait.timed_out() && s.jobs.is_empty() {
                    break None;
                }
            }
        };
        match job {
            Some(job) => {
                if catch_unwind(AssertUnwindSafe(job)).is_err() {
                    tracing::error!("a guest operation panicked");
                }
            }
            None => {
                pool.threads.fetch_sub(1, Ordering::AcqRel);
                return;
            }
        }
    }
}

fn tick(timer: Arc<Timer>, workers: Workers) {
    let mut s = timer.state.lock().expect("timer poisoned");
    loop {
        let now = Instant::now();
        match s.due.peek().map(|Reverse((at, id))| (*at, *id)) {
            Some((at, id)) if at <= now => {
                s.due.pop();
                if let Some(job) = s.jobs.remove(&id) {
                    workers.spawn(job);
                }
            }
            Some((at, _)) => {
                s = timer
                    .changed
                    .wait_timeout(s, at - now)
                    .expect("timer poisoned")
                    .0;
            }
            None => {
                let (guard, wait) = timer
                    .changed
                    .wait_timeout(s, IDLE_EXIT)
                    .expect("timer poisoned");
                s = guard;
                if wait.timed_out() && s.due.is_empty() {
                    s.running = false;
                    return;
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::mpsc;

    #[test]
    fn jobs_run_concurrently() {
        let w = Workers::new();
        let (tx, rx) = mpsc::channel();
        let started = Instant::now();
        for i in 0..8 {
            let tx = tx.clone();
            w.spawn(Box::new(move || {
                thread::sleep(Duration::from_millis(100));
                tx.send(i).unwrap();
            }));
        }
        let mut got: Vec<i32> = (0..8).map(|_| rx.recv().unwrap()).collect();
        got.sort();
        assert_eq!(got, (0..8).collect::<Vec<_>>());
        assert!(
            started.elapsed() < Duration::from_millis(400),
            "{:?}",
            started.elapsed()
        );
    }

    #[test]
    fn timer_fires_in_order() {
        let w = Workers::new();
        let (tx, rx) = mpsc::channel();
        for (i, ms) in [(2, 60u64), (1, 20), (3, 100)] {
            let tx = tx.clone();
            w.after(
                Duration::from_millis(ms),
                Box::new(move || tx.send(i).unwrap()),
            );
        }
        let got: Vec<i32> = (0..3)
            .map(|_| rx.recv_timeout(Duration::from_secs(2)).unwrap())
            .collect();
        assert_eq!(got, vec![1, 2, 3]);
    }
}
