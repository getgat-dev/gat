//! Bound retained objects in each publication group and schedule concurrent
//! writes across all writers for a cache root.

use std::sync::{Condvar, Mutex, MutexGuard};

const MIB: u64 = 1024 * 1024;
const BUDGET: u64 = 768 * MIB;
const MIN_WEIGHT: u64 = 8 * MIB;
const MAX_WEIGHT: u64 = 128 * MIB;

// Aim to retain one large writer's worth of bytes. A strict byte target
// would serialize large files, so let up to four overlap within BUDGET.
const LARGE_GROUP_FILES: usize = 4;

#[derive(Default)]
struct Reservations {
    files: usize,
    bytes: u64,
}

impl Reservations {
    const fn admit(&mut self, size: u64, limit: u64) -> bool {
        let bytes = self.bytes.saturating_add(size);
        // An oversized input can always make progress on its own.
        if self.files > 0 && bytes > limit {
            return false;
        }
        if self.files >= LARGE_GROUP_FILES && bytes > MAX_WEIGHT {
            return false;
        }
        self.files += 1;
        self.bytes = bytes;
        true
    }
}

/// Count the full size of each retained object, including writes that
/// bypass the synchronous I/O budget. Workers reserve before writing and
/// never wait for the coordinator to publish another worker's result.
pub(crate) struct StagingWindow {
    limit: u64,
    reserved: Mutex<Reservations>,
}

impl StagingWindow {
    pub(crate) const DEFAULT_LIMIT: u64 = BUDGET;

    pub(crate) fn new(limit: u64) -> Self {
        Self {
            limit,
            reserved: Mutex::default(),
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

    fn reservations(&self) -> MutexGuard<'_, Reservations> {
        self.reserved
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    pub(crate) fn admit(&self, size: u64) -> bool {
        self.reservations().admit(size, self.limit)
    }

    /// Once the coordinator has published the preceding group, estimate
    /// how many queued objects will fit. Admission checks current sizes
    /// again when the files are opened.
    pub(crate) fn start_next(&self, sizes: impl Iterator<Item = u64>) -> usize {
        *self.reservations() = Reservations::default();
        let mut estimate = Reservations::default();
        sizes
            .take_while(|&size| estimate.admit(size, self.limit))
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
    fn deferred_groups_bound_bytes_without_serializing_large_files() {
        let window = StagingWindow::new(StagingWindow::DEFAULT_LIMIT);
        for (size, count) in [
            (8 * MIB, 16),
            (128 * MIB, 4),
            (256 * MIB, 3),
            (BUDGET, 1),
            (u64::MAX, 1),
        ] {
            let sizes = std::iter::repeat_n(size, count + 1);
            assert_eq!(window.start_next(sizes), count);
            for _ in 0..count {
                assert!(window.admit(size));
            }
            assert!(!window.admit(size));
        }
    }

    #[test]
    fn queued_files_that_grow_still_share_one_byte_budget() {
        let window = StagingWindow::new(StagingWindow::DEFAULT_LIMIT);
        assert_eq!(window.start_next([8 * MIB; 16].into_iter()), 16);
        assert!(window.admit(512 * MIB));
        assert!(!window.admit(512 * MIB));
        assert!(window.admit(256 * MIB));
        assert!(!window.admit(1));
        assert_eq!(window.start_next([u64::MAX, 1].into_iter()), 1);
        assert!(window.admit(u64::MAX));
        assert!(!window.admit(1));
    }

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
