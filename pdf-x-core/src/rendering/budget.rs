//! Process-wide memory budget for large transient rendering allocations.
//!
//! Parallel page rendering bounds the number of in-flight pages to `O(workers)`,
//! but a single page can allocate tens or hundreds of megabytes of transient
//! buffers (e.g. full-resolution JPX codestream decode or large offscreen
//! compositing layers). [`MemoryBudget`] coordinates those heavy allocations
//! across worker threads so peak RSS stays bounded without changing any pixel
//! math or breaking serial-vs-parallel byte identity.

use std::cell::Cell;
use std::sync::{Condvar, Mutex, OnceLock};

thread_local! {
    /// Number of active [`BudgetPermit`] guards held by the current thread.
    /// Nested acquisitions (`depth > 0`) still account their bytes in `used`,
    /// but never block — preventing nested-permit deadlocks across workers.
    static HELD_DEPTH: Cell<usize> = const { Cell::new(0) };
}

/// Allocations smaller than this threshold bypass the global budget lock.
pub const LARGE_ALLOC_THRESHOLD: usize = 4 * 1024 * 1024;

/// Default total transient memory budget across all worker threads (512 MiB).
pub const DEFAULT_MEMORY_BUDGET_BYTES: usize = 512 * 1024 * 1024;

/// Byte-weighted admission controller with RAII release.
pub struct MemoryBudget {
    limit: usize,
    state: Mutex<usize>,
    cvar: Condvar,
}

impl MemoryBudget {
    /// Create a budget with the given byte limit.
    pub fn new(limit: usize) -> Self {
        Self {
            limit: limit.max(1),
            state: Mutex::new(0),
            cvar: Condvar::new(),
        }
    }

    /// Configured byte limit.
    pub fn limit(&self) -> usize {
        self.limit
    }

    /// Acquire a permit for `bytes`.
    ///
    /// Requests below [`LARGE_ALLOC_THRESHOLD`] return immediately with zero
    /// synchronization. When `used == 0`, or when the current thread already
    /// holds an outer permit (`depth > 0`), the request is admitted without
    /// blocking so forward progress is always guaranteed (zero deadlock).
    pub fn acquire(&self, bytes: usize) -> BudgetPermit<'_> {
        if bytes < LARGE_ALLOC_THRESHOLD {
            return BudgetPermit {
                budget: None,
                bytes: 0,
            };
        }
        let depth = HELD_DEPTH.with(|d| d.get());
        let mut used = self.state.lock().unwrap_or_else(|e| e.into_inner());
        while depth == 0 && *used > 0 && used.saturating_add(bytes) > self.limit {
            used = self.cvar.wait(used).unwrap_or_else(|e| e.into_inner());
        }
        *used = used.saturating_add(bytes);
        HELD_DEPTH.with(|d| d.set(depth + 1));
        BudgetPermit {
            budget: Some(self),
            bytes,
        }
    }

    fn release(&self, bytes: usize) {
        if bytes == 0 {
            return;
        }
        let mut used = self.state.lock().unwrap_or_else(|e| e.into_inner());
        *used = used.saturating_sub(bytes);
        self.cvar.notify_all();
    }
}

/// RAII guard that releases its reserved bytes on drop.
pub struct BudgetPermit<'a> {
    budget: Option<&'a MemoryBudget>,
    bytes: usize,
}

impl Drop for BudgetPermit<'_> {
    fn drop(&mut self) {
        if let Some(budget) = self.budget {
            HELD_DEPTH.with(|d| d.set(d.get().saturating_sub(1)));
            budget.release(self.bytes);
        }
    }
}

fn configured_budget_bytes() -> usize {
    std::env::var("PDFX_MEMORY_BUDGET_MB")
        .ok()
        .and_then(|v| v.trim().parse::<usize>().ok())
        .filter(|&mb| mb > 0)
        .map(|mb| mb.saturating_mul(1024 * 1024))
        .unwrap_or(DEFAULT_MEMORY_BUDGET_BYTES)
}

/// Process-wide rendering memory budget (overridable via `PDFX_MEMORY_BUDGET_MB`).
pub fn global() -> &'static MemoryBudget {
    static BUDGET: OnceLock<MemoryBudget> = OnceLock::new();
    BUDGET.get_or_init(|| MemoryBudget::new(configured_budget_bytes()))
}

/// Acquire a permit from the process-wide rendering memory budget.
pub fn acquire(bytes: usize) -> BudgetPermit<'static> {
    global().acquire(bytes)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};

    #[test]
    fn small_allocations_bypass_budget() {
        let budget = MemoryBudget::new(8 * 1024 * 1024);
        let _p1 = budget.acquire(1024);
        let _p2 = budget.acquire(LARGE_ALLOC_THRESHOLD - 1);
        assert_eq!(*budget.state.lock().unwrap(), 0);
    }

    #[test]
    fn oversized_request_proceeds_when_idle() {
        let budget = MemoryBudget::new(16 * 1024 * 1024);
        let permit = budget.acquire(64 * 1024 * 1024);
        assert_eq!(*budget.state.lock().unwrap(), 64 * 1024 * 1024);
        drop(permit);
        assert_eq!(*budget.state.lock().unwrap(), 0);
    }

    #[test]
    fn concurrent_permits_respect_limit() {
        let budget = Arc::new(MemoryBudget::new(16 * 1024 * 1024));
        let active = Arc::new(AtomicUsize::new(0));
        let max_active = Arc::new(AtomicUsize::new(0));

        std::thread::scope(|s| {
            for _ in 0..4 {
                let budget = Arc::clone(&budget);
                let active = Arc::clone(&active);
                let max_active = Arc::clone(&max_active);
                s.spawn(move || {
                    let _permit = budget.acquire(8 * 1024 * 1024);
                    let cur = active.fetch_add(1, Ordering::SeqCst) + 1;
                    max_active.fetch_max(cur, Ordering::SeqCst);
                    std::thread::sleep(std::time::Duration::from_millis(10));
                    active.fetch_sub(1, Ordering::SeqCst);
                });
            }
        });

        assert!(max_active.load(Ordering::SeqCst) <= 2);
        assert_eq!(*budget.state.lock().unwrap(), 0);
    }

    #[test]
    fn nested_acquire_never_deadlocks_above_limit() {
        let budget = Arc::new(MemoryBudget::new(8 * 1024 * 1024));
        std::thread::scope(|s| {
            for _ in 0..4 {
                let budget = Arc::clone(&budget);
                s.spawn(move || {
                    let _outer = budget.acquire(8 * 1024 * 1024);
                    let _inner = budget.acquire(8 * 1024 * 1024);
                });
            }
        });
        assert_eq!(*budget.state.lock().unwrap(), 0);
    }
}
