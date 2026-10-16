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

pub fn park() {
    let rc = unsafe { host::lacho_wait() };
    let waiting = std::mem::take(&mut *WAITING.lock().expect("wakers"));
    for waker in waiting {
        waker.wake();
    }
    if rc != 0 {
        std::process::exit(0);
    }
}
