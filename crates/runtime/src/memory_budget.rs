use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use wasmtime::ResourceLimiter;

/// `usize::MAX` means no limit at this level.
pub const UNLIMITED: usize = usize::MAX;

#[derive(Debug)]
struct Budget {
    limit: usize,
    used: usize,
}

type Level = Arc<Mutex<Budget>>;

/// Linear-memory budget enforced across nested levels (host → org → app).
///
/// Wasmtime invokes the limiter before initial allocation and every grow. A
/// grow succeeds only if every level has room; the delta is then charged to
/// all of them. Each Store owns one handle; dropping it returns that Store's
/// allocation to every level.
pub struct AppMemoryBudget {
    levels: Vec<Level>,
    owned: usize,
    pending: usize,
    /// Set when any handle sharing it was refused a grow. Shared by `fork`.
    refused: Arc<AtomicBool>,
}

impl AppMemoryBudget {
    pub fn new(limit: usize) -> Self {
        Self {
            levels: vec![Arc::new(Mutex::new(Budget { limit, used: 0 }))],
            owned: 0,
            pending: 0,
            refused: Arc::new(AtomicBool::new(false)),
        }
    }

    /// Another handle charging the same levels.
    pub fn fork(&self) -> Self {
        Self {
            levels: self.levels.clone(),
            owned: 0,
            pending: 0,
            refused: Arc::clone(&self.refused),
        }
    }

    /// A handle with one more nested level below this one.
    pub fn child(&self, limit: usize) -> Self {
        let mut levels = self.levels.clone();
        levels.push(Arc::new(Mutex::new(Budget { limit, used: 0 })));
        Self {
            levels,
            owned: 0,
            pending: 0,
            refused: Arc::new(AtomicBool::new(false)),
        }
    }

    fn innermost(&self) -> &Level {
        self.levels.last().expect("budget has at least one level")
    }

    /// Resize the innermost level. Existing use is kept; further grows are refused.
    pub fn set_limit(&self, limit: usize) {
        self.innermost()
            .lock()
            .expect("app memory budget poisoned")
            .limit = limit;
    }

    pub fn limit(&self) -> usize {
        self.innermost()
            .lock()
            .expect("app memory budget poisoned")
            .limit
    }

    pub fn used(&self) -> usize {
        self.innermost()
            .lock()
            .expect("app memory budget poisoned")
            .used
    }

    /// Room left before any level refuses a grow.
    pub fn remaining(&self) -> usize {
        self.levels
            .iter()
            .map(|level| {
                let b = level.lock().expect("app memory budget poisoned");
                b.limit.saturating_sub(b.used)
            })
            .min()
            .unwrap_or(0)
    }

    pub fn owned(&self) -> usize {
        self.owned
    }

    /// True once since the last call if a grow was refused for lack of room.
    pub fn take_refused(&self) -> bool {
        self.refused.swap(false, Ordering::AcqRel)
    }

    fn release(&self, bytes: usize) {
        for level in &self.levels {
            if let Ok(mut b) = level.lock() {
                b.used = b.used.saturating_sub(bytes);
            }
        }
    }
}

impl ResourceLimiter for AppMemoryBudget {
    fn memory_growing(
        &mut self,
        current: usize,
        desired: usize,
        maximum: Option<usize>,
    ) -> wasmtime::Result<bool> {
        // A pending allowance from the previous callback succeeded if
        // memory_grow_failed was not called before this callback.
        self.pending = 0;
        if desired <= current || maximum.is_some_and(|maximum| desired > maximum) {
            return Ok(desired <= current);
        }
        let delta = desired - current;
        let mut guards: Vec<_> = self
            .levels
            .iter()
            .map(|level| level.lock().expect("app memory budget poisoned"))
            .collect();
        for b in guards.iter() {
            match b.used.checked_add(delta) {
                Some(next) if next <= b.limit => {}
                _ => {
                    self.refused.store(true, Ordering::Release);
                    return Ok(false);
                }
            }
        }
        for b in guards.iter_mut() {
            b.used += delta;
        }
        drop(guards);
        self.owned += delta;
        self.pending = delta;
        Ok(true)
    }

    fn memory_grow_failed(&mut self, _error: wasmtime::Error) -> wasmtime::Result<()> {
        if self.pending > 0 {
            self.release(self.pending);
            self.owned = self.owned.saturating_sub(self.pending);
            self.pending = 0;
        }
        Ok(())
    }

    fn table_growing(
        &mut self,
        _current: usize,
        _desired: usize,
        _maximum: Option<usize>,
    ) -> wasmtime::Result<bool> {
        Ok(true)
    }
}

impl Drop for AppMemoryBudget {
    fn drop(&mut self) {
        if self.owned > 0 {
            self.release(self.owned);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sums_memory_across_store_handles() {
        let root = AppMemoryBudget::new(10);
        let mut guest = root.fork();
        let mut addon = root.fork();
        assert!(guest.memory_growing(0, 6, None).unwrap());
        assert!(!addon.memory_growing(0, 5, None).unwrap());
        assert!(addon.memory_growing(0, 4, None).unwrap());
        drop(guest);
        assert!(addon.memory_growing(4, 9, None).unwrap());
    }

    #[test]
    fn set_limit_resizes_shared_cap() {
        let root = AppMemoryBudget::new(4);
        let mut guest = root.fork();
        assert!(guest.memory_growing(0, 4, None).unwrap());
        assert!(!guest.memory_growing(4, 6, None).unwrap());
        root.set_limit(8);
        assert!(guest.memory_growing(4, 6, None).unwrap());
    }

    #[test]
    fn lowering_the_cap_keeps_existing_use_and_refuses_further_grow() {
        let root = AppMemoryBudget::new(10);
        let mut guest = root.fork();
        assert!(guest.memory_growing(0, 8, None).unwrap());
        root.set_limit(4);
        assert_eq!(root.used(), 8);
        assert_eq!(guest.owned(), 8);
        assert!(!guest.memory_growing(8, 9, None).unwrap());
    }

    #[test]
    fn app_level_cannot_exceed_its_cap_even_when_org_has_room() {
        let host = AppMemoryBudget::new(UNLIMITED);
        let org = host.child(100);
        let mut app = org.child(10);
        assert!(app.memory_growing(0, 10, None).unwrap());
        assert!(!app.memory_growing(10, 11, None).unwrap());
        assert_eq!(org.used(), 10);
    }

    #[test]
    fn one_app_cannot_take_more_than_the_org_pool() {
        let org = AppMemoryBudget::new(UNLIMITED).child(12);
        let mut a = org.child(UNLIMITED);
        let mut b = org.child(UNLIMITED);
        assert!(a.memory_growing(0, 8, None).unwrap());
        assert!(!b.memory_growing(0, 5, None).unwrap());
        assert!(b.memory_growing(0, 4, None).unwrap());
        assert_eq!(org.used(), 12);
        drop(a);
        assert_eq!(org.used(), 4);
        assert_eq!(b.remaining(), 8);
    }

    #[test]
    fn refusal_is_visible_through_a_fork() {
        let budget = AppMemoryBudget::new(4).child(UNLIMITED);
        let probe = budget.fork();
        let mut store = budget;
        assert!(!probe.take_refused());
        assert!(!store.memory_growing(0, 5, None).unwrap());
        assert!(probe.take_refused());
        assert!(!probe.take_refused(), "flag resets after take");
    }

    #[test]
    fn host_level_caps_every_org() {
        let host = AppMemoryBudget::new(10);
        let mut a = host.child(UNLIMITED).child(UNLIMITED);
        let mut b = host.child(UNLIMITED).child(UNLIMITED);
        assert!(a.memory_growing(0, 7, None).unwrap());
        assert!(!b.memory_growing(0, 4, None).unwrap());
        assert!(b.memory_growing(0, 3, None).unwrap());
    }
}
