//! `pthread_create` and futex wait for wasm32-wasip3.
//!
//! The libc that ships with this target answers `pthread_create` with
//! ENOTSUP, and its futex wait traps. `std::thread` and `std::sync` both go
//! through those two symbols. Component-model threads already have a stack
//! and thread-local storage; this object starts one and parks it.

#![no_std]

use core::cell::UnsafeCell;
use core::ptr;

const SLOTS: usize = 32;
const WAITERS: usize = 64;
const FUTEX_YIELD: i32 = 1;
const EAGAIN: i32 = 11;

unsafe extern "C" {
    fn lacho_thread_start(slot: i32);
}

#[link(wasm_import_module = "$root")]
unsafe extern "C" {
    #[link_name = "[thread-new-indirect-v0]"]
    fn thread_new_indirect(start: i32, context: i32) -> i32;
    #[link_name = "[thread-index]"]
    fn thread_index() -> i32;
    #[link_name = "[thread-yield]"]
    fn thread_yield() -> i32;
    #[link_name = "[thread-suspend]"]
    fn thread_suspend() -> i32;
    #[link_name = "[thread-resume-later]"]
    fn thread_resume_later(thread: i32);
    #[link_name = "[thread-yield-then-resume]"]
    fn thread_yield_then_resume(thread: i32) -> i32;
}

#[derive(Copy, Clone)]
struct Slot {
    used: bool,
    start: Option<extern "C" fn(*mut u8) -> *mut u8>,
    arg: *mut u8,
    thread: i32,
    finished: bool,
    joiner: Option<i32>,
    detached: bool,
}

#[derive(Copy, Clone)]
struct Waiter {
    addr: *mut i32,
    thread: i32,
    live: bool,
}

struct Threads {
    slots: [Slot; SLOTS],
    waiters: [Waiter; WAITERS],
}

// Cooperative threads only switch at the imports below, so this state is
// touched by one thread at a time.
static THREADS: Shared<Threads> = Shared(UnsafeCell::new(Threads {
    slots: [Slot {
        used: false,
        start: None,
        arg: ptr::null_mut(),
        thread: 0,
        finished: false,
        joiner: None,
        detached: false,
    }; SLOTS],
    waiters: [Waiter {
        addr: ptr::null_mut(),
        thread: 0,
        live: false,
    }; WAITERS],
}));

struct Shared<T>(UnsafeCell<T>);
unsafe impl<T> Sync for Shared<T> {}

fn threads() -> &'static mut Threads {
    unsafe { &mut *THREADS.0.get() }
}

#[no_mangle]
pub unsafe extern "C" fn pthread_create(
    thread: *mut *mut u8,
    _attr: *const u8,
    start: extern "C" fn(*mut u8) -> *mut u8,
    arg: *mut u8,
) -> i32 {
    let id = {
        let state = threads();
        let Some(slot_i) = state.slots.iter().position(|slot| !slot.used) else {
            return EAGAIN;
        };
        state.slots[slot_i] = Slot {
            used: true,
            start: Some(start),
            arg,
            thread: 0,
            finished: false,
            joiner: None,
            detached: false,
        };
        let id = thread_new_indirect(lacho_thread_start as *const () as usize as i32, slot_i as i32);
        state.slots[slot_i].thread = id;
        ptr::write(thread, state.slots.as_mut_ptr().add(slot_i) as *mut u8);
        id
    };
    // Run the new thread until it parks, then continue here.
    thread_yield_then_resume(id);
    0
}

#[no_mangle]
pub unsafe extern "C" fn pthread_detach(thread: *mut u8) -> i32 {
    let slot = &mut *(thread as *mut Slot);
    slot.detached = true;
    if slot.finished {
        slot.used = false;
    }
    0
}

#[no_mangle]
pub unsafe extern "C" fn pthread_join(thread: *mut u8, _ret: *mut *mut u8) -> i32 {
    let slot = thread as *mut Slot;
    if !(*slot).finished {
        (*slot).joiner = Some(thread_index());
        if !(*slot).finished {
            thread_suspend();
        }
    }
    (*slot).used = false;
    0
}

#[no_mangle]
pub unsafe extern "C" fn pthread_self() -> *mut u8 {
    thread_index() as *mut u8
}

#[no_mangle]
pub unsafe extern "C" fn lacho_thread_body(slot_i: i32) {
    let (start, arg) = {
        let slot = &mut threads().slots[slot_i as usize];
        (slot.start.take(), slot.arg)
    };
    if let Some(start) = start {
        start(arg);
    }
    let joiner = {
        let slot = &mut threads().slots[slot_i as usize];
        slot.finished = true;
        let joiner = slot.joiner.take();
        if slot.detached {
            slot.used = false;
        }
        joiner
    };
    if let Some(joiner) = joiner {
        thread_resume_later(joiner);
    }
}

#[no_mangle]
pub unsafe extern "C" fn __wrap___wasilibc_futex_wait(
    addr: *mut i32,
    val: i32,
    _clk: i32,
    _at: *const u8,
    flags: i32,
) -> i32 {
    if flags & FUTEX_YIELD != 0 {
        thread_yield();
        return 0;
    }
    if ptr::read_volatile(addr) != val {
        return -EAGAIN;
    }
    let me = thread_index();
    {
        let state = threads();
        let Some(waiter) = state.waiters.iter_mut().find(|waiter| !waiter.live) else {
            return -EAGAIN;
        };
        waiter.addr = addr;
        waiter.thread = me;
        waiter.live = true;
        if ptr::read_volatile(addr) != val {
            waiter.live = false;
            return -EAGAIN;
        }
    }
    thread_suspend();
    {
        let state = threads();
        if let Some(waiter) = state
            .waiters
            .iter_mut()
            .find(|waiter| waiter.live && waiter.thread == me && waiter.addr == addr)
        {
            waiter.live = false;
        }
    }
    0
}

#[no_mangle]
pub unsafe extern "C" fn __wrap___wasilibc_futex_wake(
    addr: *mut i32,
    count: i32,
    _flags: i32,
) -> i32 {
    let limit = if count < 0 { usize::MAX } else { count as usize };
    let mut wake = [0i32; WAITERS];
    let mut n = 0;
    {
        let state = threads();
        for waiter in state.waiters.iter_mut() {
            if n >= limit {
                break;
            }
            if waiter.live && waiter.addr == addr {
                waiter.live = false;
                wake[n] = waiter.thread;
                n += 1;
            }
        }
    }
    // Run each waiter before we return. A later park in this thread blocks the
    // only host thread, so a queued resume would never be reached.
    for thread in wake.iter().take(n) {
        thread_yield_then_resume(*thread);
    }
    0
}

#[used]
static ENTRY: unsafe extern "C" fn(i32) = lacho_thread_start;
