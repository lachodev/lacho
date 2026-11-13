//! One shared linear memory per app. The guest and each engine (SQLite,
//! Valkey, Postgres) import it; engines run on worker threads, so a database
//! call never blocks the guest, and one memory image holds the whole app.

use std::sync::{Arc, Condvar, Mutex};
use std::time::Duration;

use anyhow::{bail, Result};
use wasmtime::{AsContext, AsContextMut, Memory, SharedMemory};

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum GateState {
    /// Engines were restored from images; their bytes arrive with the
    /// guest's memory image.
    Closed,
    Open,
    Failed,
}

/// Held closed while the app's memory image is being restored. Engine calls
/// (from the guest, the gateway or the console) wait here.
#[derive(Clone)]
pub struct MemoryGate(Arc<(Mutex<GateState>, Condvar)>);

impl MemoryGate {
    pub fn open() -> Self {
        Self(Arc::new((Mutex::new(GateState::Open), Condvar::new())))
    }

    pub fn closed() -> Self {
        Self(Arc::new((Mutex::new(GateState::Closed), Condvar::new())))
    }

    pub fn set_open(&self) {
        self.set(GateState::Open);
    }

    pub fn set_failed(&self) {
        self.set(GateState::Failed);
    }

    fn set(&self, state: GateState) {
        let (lock, cv) = &*self.0;
        *lock.lock().expect("memory gate") = state;
        cv.notify_all();
    }

    pub fn is_open(&self) -> bool {
        *self.0 .0.lock().expect("memory gate") == GateState::Open
    }

    /// Wait until the memory image is in place.
    pub fn wait(&self, timeout: Duration) -> Result<()> {
        let (lock, cv) = &*self.0;
        let guard = lock.lock().expect("memory gate");
        let (guard, _) = cv
            .wait_timeout_while(guard, timeout, |s| *s == GateState::Closed)
            .expect("memory gate");
        match *guard {
            GateState::Open => Ok(()),
            GateState::Failed => bail!("the app's memory image failed to restore"),
            GateState::Closed => bail!("the app's memory image was not restored in time"),
        }
    }
}

/// The app's shared memory and its restore gate.
#[derive(Clone)]
pub struct AppMemory {
    pub memory: SharedMemory,
    pub gate: MemoryGate,
}

/// An engine's linear memory: its own, or the app's shared one.
pub(crate) enum EngineMemory {
    Own(Memory),
    Shared(SharedMemory),
}

impl EngineMemory {
    pub(crate) fn write(&self, store: impl AsContextMut, offset: usize, bytes: &[u8]) -> Result<()> {
        match self {
            Self::Own(m) => Ok(m.write(store, offset, bytes)?),
            Self::Shared(m) => {
                let cells = m.data();
                if offset.checked_add(bytes.len()).is_none_or(|end| end > cells.len()) {
                    bail!("write past the shared memory");
                }
                // SAFETY: the engine's store is borrowed by this call, and the
                // engine owns this range (its own allocation).
                unsafe {
                    std::ptr::copy_nonoverlapping(bytes.as_ptr(), (cells.as_ptr() as *mut u8).add(offset), bytes.len());
                }
                Ok(())
            }
        }
    }

    pub(crate) fn read(&self, store: impl AsContext, offset: usize, out: &mut [u8]) -> Result<()> {
        match self {
            Self::Own(m) => Ok(m.read(store, offset, out)?),
            Self::Shared(m) => {
                let cells = m.data();
                if offset.checked_add(out.len()).is_none_or(|end| end > cells.len()) {
                    bail!("read past the shared memory");
                }
                // SAFETY: as in `write`.
                unsafe {
                    std::ptr::copy_nonoverlapping((cells.as_ptr() as *const u8).add(offset), out.as_mut_ptr(), out.len());
                }
                Ok(())
            }
        }
    }

    pub(crate) fn data_size(&self, store: impl AsContext) -> usize {
        match self {
            Self::Own(m) => m.data_size(store),
            Self::Shared(m) => m.data_size(),
        }
    }

    pub(crate) fn is_shared(&self) -> bool {
        matches!(self, Self::Shared(_))
    }
}
