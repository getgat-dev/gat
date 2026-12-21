//! Bound retained objects in each publication group and schedule concurrent
//! writes across all writers for a cache root.

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Condvar, Mutex};

const MIB: u64 = 1024 * 1024;
const BUDGET: u64 = 768 * MIB;
const MIN_WEIGHT: u64 = 8 * MIB;
const MAX_WEIGHT: u64 = 128 * MIB;

// A worker must never wait for the coordinator to publish other workers'
// results. Reserve before writing, using the size from the coherent read.
// One object larger than the budget can make progress on its own.
pub(crate) struct StagingWindow {
    limit: usize,
    remaining: AtomicUsize,
}

impl StagingWindow {
    pub(crate) const DEFAULT_LIMIT: usize = 128 * 1024 * 1024;

    pub(crate) const fn new(limit: usize) -> Self {
        Self {
            limit,
            remaining: AtomicUsize::new(limit),
        }
    }

    #[cfg(test)]
    pub(crate) fn retained_sizes(objects: &std::path::Path) -> Vec<u64> {
        std::fs::read_dir(objects)
            .unwrap()
            .map(Result::unwrap)
            .filter(|f| f.file_name().to_string_lossy().starts_with("tmp-"))
            .map(|f| f.metadata().unwrap().len())
            .collect()
    }

    fn charge(&self, size: u64) -> usize {
        usize::try_from(size).unwrap_or(usize::MAX).min(self.limit)
    }

    pub(crate) fn admit(&self, size: u64) -> bool {
        let charge = self.charge(size);
        self.remaining
            .try_update(Ordering::Relaxed, Ordering::Relaxed, |left| {
                left.checked_sub(charge)
            })
            .is_ok()
    }

    /// Once the coordinator has published the preceding group, estimate
    /// how many queued objects will fit. Admission checks current sizes
    /// again when the files are opened.
    pub(crate) fn start_next(&self, sizes: impl Iterator<Item = u64>) -> usize {
        self.remaining.store(self.limit, Ordering::Relaxed);
        let mut left = self.limit;
        sizes
            .take_while(|&size| {
                let Some(next) = left.checked_sub(self.charge(size)) else {
                    return false;
                };
                left = next;
                true
            })
            .count()
    }
}

/// A weight limit for synchronous writes. Small files bypass the lock.
#[derive(Debug, Default)]
pub(super) struct StagingBudget {
    active: Mutex<u64>,
    available: Condvar,
}

pub(super) struct WritePermit<'a> {
    budget: &'a StagingBudget,
    weight: u64,
}

impl StagingBudget {
    /// Hold a permit only around synchronous writes. In particular a
    /// worker must never wait for a nested Rayon task with a permit held.
    /// Cap individual weights so a large file can still overlap other I/O.
    pub(super) fn acquire(&self, size: u64) -> Option<WritePermit<'_>> {
        if size < MIN_WEIGHT {
            return None;
        }
        let weight = size.min(MAX_WEIGHT);
        let active = self
            .active
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let mut active = self
            .available
            .wait_while(active, |total| *total + weight > BUDGET)
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        *active += weight;
        Some(WritePermit {
            budget: self,
            weight,
        })
    }
}

impl Drop for WritePermit<'_> {
    fn drop(&mut self) {
        *self
            .budget
            .active
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) -= self.weight;
        // A smaller request may fit even if the longest waiter cannot.
        self.budget.available.notify_all();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn small_files_bypass_saturation_and_an_oversized_writer_can_make_progress() {
        let budget = StagingBudget::default();
        let full = (0..BUDGET / MAX_WEIGHT)
            .map(|_| budget.acquire(u64::MAX).unwrap())
            .collect::<Vec<_>>();
        assert_eq!(*budget.active.lock().unwrap(), BUDGET);
        assert!(budget.acquire(MIN_WEIGHT - 1).is_none());
        std::thread::scope(|scope| {
            let waiting = scope.spawn(|| budget.acquire(MAX_WEIGHT).unwrap());
            drop(full);
            let permit = waiting.join().unwrap();
            assert_eq!(*budget.active.lock().unwrap(), MAX_WEIGHT);
            drop(permit);
        });
        assert_eq!(*budget.active.lock().unwrap(), 0);
    }
}
