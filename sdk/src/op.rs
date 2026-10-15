//! Host operations as futures, and the executor that polls the app's tasks.
//!
//! The host calls into the guest only to start a task, deliver an operation
//! result, or cancel a task. Each call runs every task that can make progress
//! and returns; nothing in the guest blocks.

use std::cell::RefCell;
use std::collections::{HashMap, VecDeque};
use std::future::Future;
use std::pin::Pin;
use std::task::{Context, Poll, RawWaker, RawWakerVTable, Waker};

use lacho_guest_io::abi;

use crate::host;

type Task = Pin<Box<dyn Future<Output = ()>>>;

thread_local! {
    static TASKS: RefCell<HashMap<u32, Task>> = RefCell::new(HashMap::new());
    static READY: RefCell<VecDeque<u32>> = const { RefCell::new(VecDeque::new()) };
    static RESULTS: RefCell<HashMap<u32, (i32, Vec<u8>)>> = RefCell::new(HashMap::new());
    static WAITERS: RefCell<HashMap<u32, Waker>> = RefCell::new(HashMap::new());
}

fn waker(task: u32) -> Waker {
    unsafe fn clone(p: *const ()) -> RawWaker {
        RawWaker::new(p, &VTABLE)
    }
    unsafe fn wake(p: *const ()) {
        READY.with(|r| r.borrow_mut().push_back(p as usize as u32));
    }
    unsafe fn drop(_: *const ()) {}
    static VTABLE: RawWakerVTable = RawWakerVTable::new(clone, wake, wake, drop);
    // SAFETY: the vtable only reads the task id stored in the pointer.
    unsafe { Waker::from_raw(RawWaker::new(task as usize as *const (), &VTABLE)) }
}

pub(crate) fn spawn(task: u32, fut: impl Future<Output = ()> + 'static) {
    TASKS.with(|t| t.borrow_mut().insert(task, Box::pin(fut)));
    READY.with(|r| r.borrow_mut().push_back(task));
}

/// Poll every task that was woken until none is.
pub(crate) fn run() {
    loop {
        let Some(id) = READY.with(|r| r.borrow_mut().pop_front()) else {
            return;
        };
        let Some(mut task) = TASKS.with(|t| t.borrow_mut().remove(&id)) else {
            continue;
        };
        let w = waker(id);
        if task.as_mut().poll(&mut Context::from_waker(&w)).is_pending() {
            TASKS.with(|t| t.borrow_mut().insert(id, task));
        }
    }
}

/// Drop a task; its pending operations are abandoned.
pub(crate) fn cancel(task: u32) {
    let dropped = TASKS.with(|t| t.borrow_mut().remove(&task));
    drop(dropped);
}

pub(crate) fn deliver(op: u32, status: i32, payload: Vec<u8>) {
    RESULTS.with(|r| r.borrow_mut().insert(op, (status, payload)));
    if let Some(w) = WAITERS.with(|w| w.borrow_mut().remove(&op)) {
        w.wake();
    }
}

/// One submitted host operation. Resolves to `(status, payload)`. Dropping
/// it before it resolves tells the host the result is no longer wanted.
pub(crate) struct HostOp {
    op: u32,
    done: bool,
}

pub(crate) fn submit(kind: i32, payload: &[u8]) -> HostOp {
    HostOp {
        op: host::submit_op(kind, payload),
        done: false,
    }
}

impl Future for HostOp {
    type Output = (i32, Vec<u8>);

    fn poll(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        if self.op == 0 {
            self.done = true;
            return Poll::Ready((abi::STATUS_ERROR, host::NO_HOST.as_bytes().to_vec()));
        }
        let op = self.op;
        match RESULTS.with(|r| r.borrow_mut().remove(&op)) {
            Some(result) => {
                self.done = true;
                Poll::Ready(result)
            }
            None => {
                WAITERS.with(|w| w.borrow_mut().insert(op, cx.waker().clone()));
                Poll::Pending
            }
        }
    }
}

impl Drop for HostOp {
    fn drop(&mut self) {
        if self.op == 0 || self.done {
            return;
        }
        let op = self.op;
        WAITERS.with(|w| w.borrow_mut().remove(&op));
        if RESULTS.with(|r| r.borrow_mut().remove(&op)).is_none() {
            host::abandon_op(op);
        }
    }
}

/// Wait for `duration` without holding the instance: other requests run
/// meanwhile.
pub async fn sleep(duration: std::time::Duration) {
    let ms = duration.as_millis().min(u64::MAX as u128) as u64;
    submit(abi::OP_SLEEP, &ms.to_le_bytes()).await;
}

#[cfg(test)]
pub(crate) fn poll_now<F: Future>(fut: F) -> F::Output {
    let mut fut = std::pin::pin!(fut);
    match fut.as_mut().poll(&mut Context::from_waker(Waker::noop())) {
        Poll::Ready(v) => v,
        Poll::Pending => panic!("future did not resolve off-host"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::Cell;
    use std::rc::Rc;

    struct Wait(u32);
    impl Future for Wait {
        type Output = Vec<u8>;
        fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Vec<u8>> {
            match RESULTS.with(|r| r.borrow_mut().remove(&self.0)) {
                Some((_, v)) => Poll::Ready(v),
                None => {
                    WAITERS.with(|w| w.borrow_mut().insert(self.0, cx.waker().clone()));
                    Poll::Pending
                }
            }
        }
    }

    #[test]
    fn tasks_resume_when_their_operation_is_delivered() {
        let seen = Rc::new(Cell::new(0u32));
        for (task, op) in [(1u32, 10u32), (2, 20)] {
            let seen = Rc::clone(&seen);
            spawn(task, async move {
                let v = Wait(op).await;
                seen.set(seen.get() + v[0] as u32);
            });
        }
        run();
        assert_eq!(seen.get(), 0);
        deliver(20, 0, vec![2]);
        run();
        assert_eq!(seen.get(), 2);
        cancel(1);
        deliver(10, 0, vec![1]);
        run();
        assert_eq!(seen.get(), 2, "a cancelled task never resumes");
    }

    #[test]
    fn off_host_operations_fail_at_once() {
        let (status, msg) = poll_now(submit(abi::OP_FETCH, b""));
        assert_eq!(status, abi::STATUS_ERROR);
        assert_eq!(msg, host::NO_HOST.as_bytes());
    }
}
