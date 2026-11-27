//! Tokio parks here when the program is waiting on a socket. The host blocks
//! until the next request, then this wakes the accept that is pending.

use std::sync::Mutex;
use std::task::Waker;

use crate::host;

static WAITING: Mutex<Vec<Waker>> = Mutex::new(Vec::new());

pub fn register(waker: &Waker) {
    let mut waiting = WAITING.lock().expect("wakers");
    if let Some(slot) = waiting.iter_mut().find(|w| w.will_wake(waker)) {
        slot.clone_from(waker);
        return;
    }
    waiting.push(waker.clone());
}

/// Park inside a task (a blocking file or SQLite call drives the others).
/// An idle image is never taken here: the task being polled lives only on the
/// call stack.
pub fn park() {
    park_inner(false);
}

/// Park at the executor's top level. Every task is in the queue, so the host
/// may take an idle image here.
pub(crate) fn park_top() {
    park_inner(true);
}

fn park_inner(top: bool) {
    let rc = host::lacho_wait();
    let waiting = std::mem::take(&mut *WAITING.lock().expect("wakers"));
    for waker in waiting {
        waker.wake();
    }
    match rc {
        lacho_platform_host::WAIT_READY => {}
        lacho_platform_host::WAIT_DUMP if top => lacho_platform_host::pause(),
        lacho_platform_host::WAIT_DUMP => {}
        _ => std::process::exit(0),
    }
}
