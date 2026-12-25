//! The admitted transfer obligations, completed in any order and retired
//! in input order.

use gat_core::progress::ProgressHandle;
use std::collections::{HashMap, VecDeque};
use std::num::NonZeroUsize;

/// Identity used by selection to admit one transfer for several paths.
pub(super) trait Transfer {
    type Key: Eq + std::hash::Hash;

    fn key(&self) -> Self::Key;
}

struct Slot<T, S> {
    item: T,
    status: Option<S>,
    entries: u64,
}

/// Admitted obligations in input order. Each obligation is addressed by its
/// operation-wide input index and retires once it and every earlier
/// obligation have completed, so retained metadata spans at most the
/// coordinator's in-flight limit while results stay in input order.
pub(super) struct InFlight<T: Transfer, S> {
    first: usize,
    slots: VecDeque<Slot<T, S>>,
    // Built only for non-adjacent repeats with visible progress. Once
    // populated, this covers exactly the live slots until the queue drains.
    positions: HashMap<T::Key, usize>,
    // Repeated paths can trigger a poll without reserving object slots.
    shared: usize,
}

impl<T: Transfer, S> Default for InFlight<T, S> {
    fn default() -> Self {
        Self {
            first: 0,
            slots: VecDeque::new(),
            positions: HashMap::new(),
            shared: 0,
        }
    }
}

impl<T: Transfer, S> InFlight<T, S> {
    /// Admitted obligations not yet retired, including completed ones
    /// waiting behind an earlier unfinished obligation.
    pub(super) fn len(&self) -> usize {
        self.slots.len()
    }

    /// Bound the walk between polls independently of the object limit.
    /// Only actual object slots can require waiting for a completion.
    pub(super) fn take_shared_window(&mut self, limit: NonZeroUsize) -> bool {
        if self.shared == 0 || self.len() + self.shared < limit.get() {
            return false;
        }
        self.shared = 0;
        true
    }

    /// Appends `item` and returns its input index.
    pub(super) fn admit(&mut self, item: T) -> usize {
        self.admit_for(item, 1)
    }

    pub(super) fn admit_for(&mut self, item: T, entries: u64) -> usize {
        let index = self.first + self.slots.len();
        if !self.positions.is_empty() {
            self.positions.insert(item.key(), index);
        }
        self.slots.push_back(Slot {
            item,
            status: None,
            entries,
        });
        index
    }

    /// The admitted, not yet retired obligation at `index`.
    ///
    /// # Panics
    /// Panics if `index` was retired or never admitted.
    pub(super) fn get(&self, index: usize) -> &T {
        &self.slots[self.offset(index)].item
    }

    pub(super) fn entries(&self, index: usize) -> u64 {
        self.slots[self.offset(index)].entries
    }

    /// A later reference joins the same pending completion. Once complete
    /// (even before retirement), it can be credited immediately. Failed
    /// requests stop admission, so an absent request has already succeeded.
    /// Returns whether the coordinator needs to poll for work now.
    #[must_use]
    pub(super) fn share(
        &mut self,
        limit: NonZeroUsize,
        progress: &ProgressHandle,
        key: T::Key,
    ) -> bool {
        if !self.slots.is_empty() {
            self.shared += 1;
        }
        if progress.is_enabled() {
            if let Some(slot) = self.shared_slot(key)
                && slot.status.is_none()
            {
                slot.entries += 1;
            } else {
                progress.inc(1);
            }
        }
        self.take_shared_window(limit)
    }

    fn shared_slot(&mut self, key: T::Key) -> Option<&mut Slot<T, S>> {
        if self.slots.back()?.item.key() == key {
            return self.slots.back_mut();
        }
        if self.positions.is_empty() {
            self.positions.extend(
                self.slots
                    .iter()
                    .enumerate()
                    .map(|(i, slot)| (slot.item.key(), self.first + i)),
            );
        }
        let index = *self.positions.get(&key)?;
        self.slots.get_mut(index - self.first)
    }

    /// Records the terminal status of the obligation at `index`.
    ///
    /// # Panics
    /// Panics if `index` is not in flight or already completed.
    pub(super) fn complete(&mut self, index: usize, status: S) {
        let offset = self.offset(index);
        assert!(
            self.slots[offset].status.replace(status).is_none(),
            "transfer obligation completed more than once"
        );
    }

    /// Retires the completed prefix in input order.
    pub(super) fn retire(&mut self, mut retired: impl FnMut(T, S)) {
        while self.slots.front().is_some_and(|slot| slot.status.is_some()) {
            let slot = self.slots.pop_front().unwrap();
            if !self.positions.is_empty() {
                self.positions.remove(&slot.item.key());
            }
            self.first += 1;
            self.shared = 0;
            retired(slot.item, slot.status.unwrap());
        }
    }

    /// Retires every completed obligation in input order and drops the
    /// unfinished ones, once a stopped coordinator will finish no more.
    pub(super) fn abandon(&mut self, mut retired: impl FnMut(T, S)) {
        self.first += self.slots.len();
        self.shared = 0;
        self.positions.clear();
        for slot in self.slots.drain(..) {
            if let Some(status) = slot.status {
                retired(slot.item, status);
            }
        }
    }

    fn offset(&self, index: usize) -> usize {
        index
            .checked_sub(self.first)
            .filter(|offset| *offset < self.slots.len())
            .expect("transfer obligation is in flight")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    impl Transfer for &'static str {
        type Key = Self;

        fn key(&self) -> Self {
            self
        }
    }

    #[test]
    fn distant_repeats_index_only_the_current_window() {
        let mut active = InFlight::default();
        for item in ["a", "b", "c"] {
            active.admit(item);
        }
        assert_eq!(active.shared_slot("c").unwrap().item, "c");
        assert!(active.positions.is_empty());
        for _ in 0..5 {
            active.shared_slot("a").unwrap().entries += 1;
            active.shared_slot("b").unwrap().entries += 1;
        }
        assert_eq!(active.entries(0), 6);
        assert_eq!(active.positions.len(), active.len());
        active.complete(0, ());
        active.retire(|_, ()| {});
        active.admit("d");
        active.admit("e");
        assert!(active.shared_slot("a").is_none());
        assert_eq!(active.shared_slot("b").unwrap().entries, 6);
        assert_eq!(active.shared_slot("d").unwrap().item, "d");
        assert_eq!(active.positions.len(), active.len());
        active.abandon(|_, ()| {});
        assert!(active.positions.is_empty());
        active.admit("f");
        assert!(active.shared_slot("d").is_none());
    }

    #[test]
    fn shared_paths_fill_the_window_without_consuming_object_slots() {
        let mut active = InFlight::default();
        let limit = NonZeroUsize::new(4).unwrap();
        let quiet = ProgressHandle::default();
        active.admit("a");
        active.admit("b");
        assert!(!active.share(limit, &quiet, "a"));
        assert!(active.share(limit, &quiet, "b"));
        assert!(active.positions.is_empty());
        assert_eq!(active.len(), 2);
        assert!(!active.take_shared_window(limit));
        assert!(!active.share(limit, &quiet, "a"));
        active.admit("c");
        assert!(active.take_shared_window(limit));
        active.complete(0, ());
        active.retire(|_, ()| {});
        active.complete(1, ());
        active.complete(2, ());
        active.retire(|_, ()| {});
        for _ in 0..limit.get() {
            assert!(!active.share(limit, &quiet, "a"));
        }
    }

    #[test]
    fn retires_completed_prefix_in_input_order() {
        let mut in_flight = InFlight::default();
        for item in ["a", "b", "c"] {
            in_flight.admit(item);
        }
        in_flight.complete(2, 'c');
        in_flight.complete(1, 'b');
        let mut retired = Vec::new();
        in_flight.retire(|item, status| retired.push((item, status)));
        assert!(retired.is_empty(), "the first obligation is still running");

        in_flight.complete(0, 'a');
        in_flight.retire(|item, status| retired.push((item, status)));
        assert_eq!(retired, [("a", 'a'), ("b", 'b'), ("c", 'c')]);
        assert_eq!(in_flight.len(), 0);
        assert_eq!(
            in_flight.admit("d"),
            3,
            "indices keep counting after retirement"
        );
        assert_eq!(*in_flight.get(3), "d");
    }

    #[test]
    #[should_panic(expected = "transfer obligation completed more than once")]
    fn completing_twice_is_rejected() {
        let mut in_flight = InFlight::default();
        in_flight.admit("a");
        in_flight.complete(0, ());
        in_flight.complete(0, ());
    }

    #[test]
    fn abandoning_retires_completions_behind_an_unfinished_obligation() {
        let mut in_flight = InFlight::default();
        for item in ["a", "b", "c", "d"] {
            in_flight.admit(item);
        }
        in_flight.complete(3, 'd');
        in_flight.complete(1, 'b');
        let mut retired = Vec::new();
        in_flight.abandon(|item, status| retired.push((item, status)));
        assert_eq!(retired, [("b", 'b'), ("d", 'd')]);
        assert_eq!(in_flight.len(), 0);
        assert_eq!(in_flight.admit("e"), 4, "indices keep counting");
    }

    #[test]
    #[should_panic(expected = "transfer obligation is in flight")]
    fn retired_indices_are_no_longer_addressable() {
        let mut in_flight = InFlight::default();
        in_flight.admit("a");
        in_flight.complete(0, ());
        in_flight.retire(|_, ()| {});
        in_flight.get(0);
    }
}
