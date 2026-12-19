//! Limit competing large local writes across all writers for a cache root.
//! This is an I/O scheduling weight, not a reservation of disk space. Small
//! files already have bounded scratch buffers and skip the lock entirely.

use std::sync::{Condvar, Mutex};

const MIB: u64 = 1024 * 1024;
const BUDGET: u64 = 512 * MIB;
const MIN_WEIGHT: u64 = 8 * MIB;
const MAX_WEIGHT: u64 = BUDGET / 4;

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
