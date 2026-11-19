//! How much of the host's native stack an engine call has used.
//!
//! Wasm frames run on the native stack of the thread that calls into the
//! engine. Wasmtime stops a call that goes past `WASM_STACK_MAX` (a trap that
//! leaves the engine's C state half undone), and a thread whose stack is
//! smaller than that is not stopped at all: it overflows. An engine that can
//! fail cleanly first (Postgres: "stack depth limit exceeded") asks here how
//! deep it is.

use std::cell::Cell;

/// Room an engine keeps below its deepest frame: its error path and the host
/// calls it makes run there (Postgres asks a kernel for 512 KiB the same way,
/// `STACK_DEPTH_SLOP`).
const SLOP: usize = 512 * 1024;

thread_local! {
    /// Where the outermost engine call on this thread entered; 0: none.
    static ENTRY: Cell<usize> = const { Cell::new(0) };
    /// The lowest address of this thread's stack; 0 not known yet, 1 unknown.
    static LOW: Cell<usize> = const { Cell::new(0) };
}

#[inline(never)]
fn here() -> usize {
    let mark = 0u8;
    std::hint::black_box(&mark) as *const u8 as usize
}

/// An engine call runs on this thread while this lives. Nested ones count
/// from the outermost.
pub(crate) struct Entered {
    outermost: bool,
}

pub(crate) fn enter() -> Entered {
    let outermost = ENTRY.with(|e| e.get() == 0);
    if outermost {
        ENTRY.with(|e| e.set(here()));
    }
    Entered { outermost }
}

impl Drop for Entered {
    fn drop(&mut self) {
        if self.outermost {
            ENTRY.with(|e| e.set(0));
        }
    }
}

/// Native stack bytes the engine call on this thread has used; `i32::MAX`
/// when less than [`SLOP`] is left before a limit (wasmtime's or the
/// thread's). 0 outside an engine call.
pub(crate) fn used() -> i32 {
    let sp = here();
    let entry = ENTRY.with(|e| e.get());
    let used = if entry > sp { entry - sp } else { 0 };
    let mut left = usize::MAX;
    if entry != 0 {
        left = left.min(crate::WASM_STACK_MAX.saturating_sub(used));
    }
    let low = stack_low();
    if low > 1 && sp > low {
        left = left.min(sp - low);
    }
    if left < SLOP {
        return i32::MAX;
    }
    used.min(i32::MAX as usize - 1) as i32
}

fn stack_low() -> usize {
    let low = LOW.with(|l| l.get());
    if low != 0 {
        return low;
    }
    let low = thread_stack_low().unwrap_or(1);
    LOW.with(|l| l.set(low));
    low
}

#[cfg(target_vendor = "apple")]
fn thread_stack_low() -> Option<usize> {
    // SAFETY: both only read the calling thread's own attributes.
    let (top, size) = unsafe {
        let me = libc::pthread_self();
        (libc::pthread_get_stackaddr_np(me) as usize, libc::pthread_get_stacksize_np(me))
    };
    top.checked_sub(size).filter(|low| *low > 0)
}

#[cfg(target_os = "linux")]
fn thread_stack_low() -> Option<usize> {
    // SAFETY: the attributes are initialized by pthread_getattr_np and
    // destroyed once read.
    unsafe {
        let mut attr: libc::pthread_attr_t = std::mem::zeroed();
        if libc::pthread_getattr_np(libc::pthread_self(), &mut attr) != 0 {
            return None;
        }
        let mut addr: *mut libc::c_void = std::ptr::null_mut();
        let mut size: libc::size_t = 0;
        let ok = libc::pthread_attr_getstack(&attr, &mut addr, &mut size) == 0;
        libc::pthread_attr_destroy(&mut attr);
        (ok && !addr.is_null()).then_some(addr as usize)
    }
}

#[cfg(not(any(target_vendor = "apple", target_os = "linux")))]
fn thread_stack_low() -> Option<usize> {
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn outside_a_call_nothing_is_used() {
        assert_eq!(used(), 0);
    }

    #[test]
    fn a_call_counts_from_its_outermost_entry() {
        let _call = enter();
        let shallow = used();
        fn deeper(n: u32) -> i32 {
            let pad = std::hint::black_box([0u8; 4096]);
            if n == 0 { used() } else { deeper(n - 1) + pad[0] as i32 }
        }
        let deep = deeper(16);
        assert!(deep > shallow + 16 * 4096, "{shallow} then {deep}");
        let _nested = enter();
        assert!(deeper(0) >= shallow);
    }

    #[test]
    fn near_the_end_of_the_threads_stack_there_is_no_room() {
        let near_end = std::thread::Builder::new()
            .stack_size(1 << 20)
            .spawn(|| {
                let _call = enter();
                // A 1 MiB stack: half of it used leaves less than SLOP.
                fn deeper(n: u32) -> i32 {
                    let pad = std::hint::black_box([0u8; 8192]);
                    let u = used();
                    if u == i32::MAX || n == 0 { u } else { deeper(n - 1) + pad[0] as i32 }
                }
                deeper(100)
            })
            .unwrap()
            .join()
            .unwrap();
        assert_eq!(near_end, i32::MAX);
    }
}
