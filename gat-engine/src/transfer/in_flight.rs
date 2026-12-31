//! The admitted transfer obligations that have not completed yet.

use gat_core::progress::ProgressHandle;
use std::collections::{BTreeMap, HashMap};
use std::num::NonZeroUsize;

/// Identity used by selection to admit one transfer for several paths.
pub(super) trait Transfer {
    type Key: Eq + std::hash::Hash;

    fn key(&self) -> Self::Key;
}

struct Slot<T> {
    item: T,
    entries: u64,
}

/// Unfinished obligations, each addressed by its operation-wide input index.
/// An obligation leaves as soon as it completes, so the coordinator's
/// in-flight limit bounds unfinished work and one slow object occupies only
/// its own slot.
pub(super) struct InFlight<T: Transfer> {
    next: usize,
    slots: BTreeMap<usize, Slot<T>>,
    // Built only for non-adjacent repeats with visible progress. Once
    // populated, this covers exactly the live slots until the last completes.
    positions: HashMap<T::Key, usize>,
    // Repeated paths can trigger a poll without reserving object slots.
    shared: usize,
}

impl<T: Transfer> Default for InFlight<T> {
    fn default() -> Self {
        Self {
            next: 0,
            slots: BTreeMap::new(),
            positions: HashMap::new(),
            shared: 0,
        }
    }
}

impl<T: Transfer> InFlight<T> {
    /// Admitted obligations that have not completed.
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

    /// Admits `item` and returns its input index.
    pub(super) fn admit(&mut self, item: T) -> usize {
        self.admit_for(item, 1)
    }

    pub(super) fn admit_for(&mut self, item: T, entries: u64) -> usize {
        let index = self.next;
        self.next += 1;
        if !self.positions.is_empty() {
            self.positions.insert(item.key(), index);
        }
        self.slots.insert(index, Slot { item, entries });
        index
    }

    /// Whether the obligation at `index` has yet to complete.
    pub(super) fn contains(&self, index: usize) -> bool {
        self.slots.contains_key(&index)
    }

    /// The unfinished obligation at `index`.
    ///
    /// # Panics
    /// Panics if `index` completed or was never admitted.
    pub(super) fn get(&self, index: usize) -> &T {
        &self.slot(index).item
    }

    pub(super) fn entries(&self, index: usize) -> u64 {
        self.slot(index).entries
    }

    /// A later reference joins the same pending completion. Once complete, it
    /// can be credited immediately. Failed requests stop admission, so an
    /// absent request has already succeeded.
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
            if let Some(slot) = self.shared_slot(key) {
                slot.entries += 1;
            } else {
                progress.inc(1);
            }
        }
        self.take_shared_window(limit)
    }

    fn shared_slot(&mut self, key: T::Key) -> Option<&mut Slot<T>> {
        let (&latest, slot) = self.slots.last_key_value()?;
        let index = if slot.item.key() == key {
            latest
        } else {
            if self.positions.is_empty() {
                self.positions
                    .extend(self.slots.iter().map(|(&i, slot)| (slot.item.key(), i)));
            }
            *self.positions.get(&key)?
        };
        self.slots.get_mut(&index)
    }

    /// Removes the obligation at `index`, whose work has finished, and
    /// returns it with the entries it supplied.
    ///
    /// # Panics
    /// Panics if `index` already completed or was never admitted.
    pub(super) fn complete(&mut self, index: usize) -> (T, u64) {
        let Slot { item, entries } = self
            .slots
            .remove(&index)
            .expect("transfer obligation is in flight");
        if !self.positions.is_empty() {
            self.positions.remove(&item.key());
        }
        if self.slots.is_empty() {
            self.shared = 0;
        }
        (item, entries)
    }

    fn slot(&self, index: usize) -> &Slot<T> {
        self.slots
            .get(&index)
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
        assert_eq!(active.complete(0), ("a", 6));
        active.admit("d");
        active.admit("e");
        assert!(active.shared_slot("a").is_none());
        assert_eq!(active.shared_slot("b").unwrap().entries, 6);
        assert_eq!(active.shared_slot("d").unwrap().item, "d");
        assert_eq!(active.positions.len(), active.len());
        for index in 1..=4 {
            active.complete(index);
        }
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
        for index in 0..3 {
            active.complete(index);
        }
        for _ in 0..limit.get() {
            assert!(!active.share(limit, &quiet, "a"));
        }
    }

    /// Completed obligations free their slots behind an unfinished one, and
    /// input indices are never reused.
    #[test]
    fn a_completion_frees_its_slot_behind_an_unfinished_obligation() {
        let mut in_flight = InFlight::default();
        for item in ["a", "b", "c"] {
            in_flight.admit(item);
        }
        assert_eq!(in_flight.complete(2), ("c", 1));
        assert_eq!(in_flight.complete(1), ("b", 1));
        assert_eq!(in_flight.len(), 1);
        assert!(in_flight.contains(0) && !in_flight.contains(1));
        assert_eq!(in_flight.admit("d"), 3);
        assert_eq!(*in_flight.get(3), "d");
    }

    #[test]
    #[should_panic(expected = "transfer obligation is in flight")]
    fn completing_twice_is_rejected() {
        let mut in_flight = InFlight::default();
        in_flight.admit("a");
        in_flight.complete(0);
        in_flight.complete(0);
    }
}
