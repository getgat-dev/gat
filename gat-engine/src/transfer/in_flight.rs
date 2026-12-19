//! The admitted transfer obligations, completed in any order and retired
//! in input order.

use gat_core::progress::ProgressHandle;
use std::collections::VecDeque;
use std::num::NonZeroUsize;

struct Slot<T, S> {
    item: T,
    status: Option<S>,
    entries: u64,
}

/// Admitted obligations in input order. Each obligation is addressed by its
/// operation-wide input index and retires once it and every earlier
/// obligation have completed, so retained metadata spans at most the
/// coordinator's in-flight limit while results stay in input order.
pub(crate) struct InFlight<T, S> {
    first: usize,
    slots: VecDeque<Slot<T, S>>,
    // Repeated paths can trigger a poll without reserving object slots.
    shared: usize,
}

impl<T, S> Default for InFlight<T, S> {
    fn default() -> Self {
        Self {
            first: 0,
            slots: VecDeque::new(),
            shared: 0,
        }
    }
}

impl<T, S> InFlight<T, S> {
    /// Admitted obligations not yet retired, including completed ones
    /// waiting behind an earlier unfinished obligation.
    pub(crate) fn len(&self) -> usize {
        self.slots.len()
    }

    /// Bound the walk between polls independently of the object limit.
    /// Only actual object slots can require waiting for a completion.
    pub(crate) fn take_shared_window(&mut self, limit: NonZeroUsize) -> bool {
        if self.shared == 0 || self.len() + self.shared < limit.get() {
            return false;
        }
        self.shared = 0;
        true
    }

    /// Appends `item` and returns its input index.
    pub(crate) fn admit(&mut self, item: T) -> usize {
        self.admit_for(item, 1)
    }

    pub(crate) fn admit_for(&mut self, item: T, entries: u64) -> usize {
        self.slots.push_back(Slot {
            item,
            status: None,
            entries,
        });
        self.first + self.slots.len() - 1
    }

    /// The admitted, not yet retired obligation at `index`.
    ///
    /// # Panics
    /// Panics if `index` was retired or never admitted.
    pub(crate) fn get(&self, index: usize) -> &T {
        &self.slots[self.offset(index)].item
    }

    pub(crate) fn entries(&self, index: usize) -> u64 {
        self.slots[self.offset(index)].entries
    }

    /// A later reference joins the same pending completion. Once complete
    /// (even before retirement), it can be credited immediately. Failed
    /// requests stop admission, so an absent request has already succeeded.
    /// Returns whether the coordinator needs to poll for work now.
    #[must_use]
    pub(crate) fn share(
        &mut self,
        limit: NonZeroUsize,
        progress: &ProgressHandle,
        matches: impl Fn(&T) -> bool,
    ) -> bool {
        if !self.slots.is_empty() {
            self.shared += 1;
        }
        if progress.is_enabled() {
            if let Some(slot) = self.slots.iter_mut().rev().find(|slot| matches(&slot.item))
                && slot.status.is_none()
            {
                slot.entries += 1;
            } else {
                progress.inc(1);
            }
        }
        self.take_shared_window(limit)
    }

    /// Records the terminal status of the obligation at `index`.
    ///
    /// # Panics
    /// Panics if `index` is not in flight or already completed.
    pub(crate) fn complete(&mut self, index: usize, status: S) {
        let offset = self.offset(index);
        assert!(
            self.slots[offset].status.replace(status).is_none(),
            "transfer obligation completed more than once"
        );
    }

    /// Retires the completed prefix in input order.
    pub(crate) fn retire(&mut self, mut retired: impl FnMut(T, S)) {
        while self.slots.front().is_some_and(|slot| slot.status.is_some()) {
            let slot = self.slots.pop_front().unwrap();
            self.first += 1;
            self.shared = 0;
            retired(slot.item, slot.status.unwrap());
        }
    }

    /// Retires every completed obligation in input order and drops the
    /// unfinished ones, once a stopped coordinator will finish no more.
    pub(crate) fn abandon(&mut self, mut retired: impl FnMut(T, S)) {
        self.first += self.slots.len();
        self.shared = 0;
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

    #[test]
    fn shared_paths_fill_the_window_without_consuming_object_slots() {
        let mut active = InFlight::default();
        let limit = NonZeroUsize::new(4).unwrap();
        let quiet = ProgressHandle::default();
        active.admit('a');
        active.admit('b');
        assert!(!active.share(limit, &quiet, |item| *item == 'a'));
        assert!(active.share(limit, &quiet, |item| *item == 'b'));
        assert_eq!(active.len(), 2);
        assert!(!active.take_shared_window(limit));
        assert!(!active.share(limit, &quiet, |_| unreachable!()));
        active.admit('c');
        assert!(active.take_shared_window(limit));
        active.complete(0, ());
        active.retire(|_, ()| {});
        active.complete(1, ());
        active.complete(2, ());
        active.retire(|_, ()| {});
        for _ in 0..limit.get() {
            assert!(!active.share(limit, &quiet, |_| unreachable!()));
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
        in_flight.admit(());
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
        in_flight.admit(());
        in_flight.complete(0, ());
        in_flight.retire(|(), ()| {});
        in_flight.get(0);
    }
}
