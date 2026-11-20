//! One WASI context for every thread of an app.
//!
//! A process has one file table, whichever thread opened a file. Guest
//! threads run on stores of their own, so the app's WASI context lives here,
//! and each store borrows it for one host call at a time.
//!
//! The lock is taken the first time a call asks for the context and released
//! when that call returns to wasm ([`release`] from the store's call hook).
//! A WASI call holds it only while it runs; a clock sleep in `poll_oneoff`
//! never asks for it (see the vendored `add_to_linker_async`).

use std::cell::UnsafeCell;
use std::sync::{Arc, Condvar, Mutex};

use wasmtime_wasi::p1::WasiP1Ctx;

/// The app's WASI context and who holds it.
pub(crate) struct SharedWasi {
    held: Mutex<bool>,
    free: Condvar,
    ctx: UnsafeCell<WasiP1Ctx>,
}

// SAFETY: `ctx` is reached only by the one store that holds `held`.
unsafe impl Send for SharedWasi {}
unsafe impl Sync for SharedWasi {}

impl SharedWasi {
    fn lock(&self) {
        let mut held = self.held.lock().unwrap_or_else(|e| e.into_inner());
        while *held {
            held = self.free.wait(held).unwrap_or_else(|e| e.into_inner());
        }
        *held = true;
    }

    fn unlock(&self) {
        *self.held.lock().unwrap_or_else(|e| e.into_inner()) = false;
        self.free.notify_one();
    }
}

/// A store's WASI context: its own, or the app's shared one.
pub(crate) enum AppWasi {
    Own(WasiP1Ctx),
    Shared(Borrow),
}

/// One store's hold on the app's shared context.
pub(crate) struct Borrow {
    shared: Arc<SharedWasi>,
    held: bool,
}

impl Borrow {
    fn release(&mut self) {
        if self.held {
            self.held = false;
            self.shared.unlock();
        }
    }
}

impl Drop for Borrow {
    fn drop(&mut self) {
        self.release();
    }
}

impl AppWasi {
    /// The context for this host call. A shared one stays locked to this
    /// store until [`Self::release`].
    pub(crate) fn get(&mut self) -> &mut WasiP1Ctx {
        match self {
            AppWasi::Own(ctx) => ctx,
            AppWasi::Shared(b) => {
                if !b.held {
                    b.shared.lock();
                    b.held = true;
                }
                // SAFETY: this store holds the lock until `release`.
                unsafe { &mut *b.shared.ctx.get() }
            }
        }
    }

    /// The shared context is locked to this store (a host call is using it).
    pub(crate) fn held(&self) -> bool {
        matches!(self, AppWasi::Shared(b) if b.held)
    }

    /// The host call returned: let the app's other threads in.
    pub(crate) fn release(&mut self) {
        if let AppWasi::Shared(b) = self {
            b.release();
        }
    }

    /// Make this context the app's shared one; returns it for the app's
    /// other threads.
    pub(crate) fn share(&mut self) -> Arc<SharedWasi> {
        if let AppWasi::Shared(b) = self {
            return Arc::clone(&b.shared);
        }
        let placeholder = AppWasi::Own(wasmtime_wasi::WasiCtxBuilder::new().build_p1());
        let AppWasi::Own(ctx) = std::mem::replace(self, placeholder) else { unreachable!() };
        let shared = Arc::new(SharedWasi { held: Mutex::new(false), free: Condvar::new(), ctx: UnsafeCell::new(ctx) });
        *self = AppWasi::joined(&shared);
        shared
    }

    /// Another thread's view of the app's shared context.
    pub(crate) fn joined(shared: &Arc<SharedWasi>) -> Self {
        AppWasi::Shared(Borrow { shared: Arc::clone(shared), held: false })
    }
}

impl From<WasiP1Ctx> for AppWasi {
    fn from(ctx: WasiP1Ctx) -> Self {
        AppWasi::Own(ctx)
    }
}

/// Release a shared context whenever a host call returns to wasm.
pub(crate) fn install_release_hook<T: 'static>(
    store: &mut wasmtime::Store<T>,
    wasi: fn(&mut T) -> &mut AppWasi,
) {
    store.call_hook(move |mut cx, hook| {
        if matches!(hook, wasmtime::CallHook::ReturningFromHost) {
            wasi(cx.data_mut()).release();
        }
        Ok(())
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_shared_context_is_held_by_one_store_at_a_time() {
        let mut main = AppWasi::Own(wasmtime_wasi::WasiCtxBuilder::new().build_p1());
        let shared = main.share();
        let mut other = AppWasi::joined(&shared);
        let _ = main.get();
        let (tx, rx) = std::sync::mpsc::channel();
        let waiter = std::thread::spawn(move || {
            let _ = other.get();
            tx.send(()).unwrap();
            other.release();
        });
        assert!(rx.recv_timeout(std::time::Duration::from_millis(100)).is_err(), "the other store got the context while main held it");
        main.release();
        rx.recv_timeout(std::time::Duration::from_secs(5)).expect("the other store never got the context");
        waiter.join().unwrap();
        let _ = main.get();
        drop(main);
        let mut again = AppWasi::joined(&shared);
        let _ = again.get();
    }
}
