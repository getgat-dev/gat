//! Failure bookkeeping shared by the streaming coordinators.

use gat_core::oid::Oid;

/// The failure of the lowest input index seen so far. Objects at or past it
/// no longer matter: the pipeline only finishes work that could still fail
/// earlier, so the reported failure is independent of completion order.
pub(super) struct LowestFailure<E>(Option<(usize, E)>);

impl<E> Default for LowestFailure<E> {
    fn default() -> Self {
        Self(None)
    }
}

impl<E> LowestFailure<E> {
    /// Records `error` for `index` unless an earlier failure is known, and
    /// reports whether it became the earliest.
    pub(super) fn record(&mut self, index: usize, error: E) -> bool {
        let earlier = self.0.as_ref().is_none_or(|(current, _)| index < *current);
        if earlier {
            self.0 = Some((index, error));
        }
        earlier
    }

    /// The index of the earliest failure.
    pub(super) fn frontier(&self) -> Option<usize> {
        self.0.as_ref().map(|(index, _)| *index)
    }

    pub(super) const fn is_set(&self) -> bool {
        self.0.is_some()
    }

    /// Whether `index` is at or past the earliest failure.
    pub(super) fn excludes(&self, index: usize) -> bool {
        self.frontier().is_some_and(|frontier| index >= frontier)
    }

    /// The earliest failure, or `cancelled()` when the pipeline stopped
    /// because the operation was cancelled.
    pub(super) fn take_or(&mut self, cancelled: impl FnOnce() -> E) -> E {
        self.0.take().map_or_else(cancelled, |(_, error)| error)
    }
}

/// Where a failed cache verification batch is attributed, the same for every
/// coordinator.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum BatchFailure {
    /// The failure names its object: it belongs to that object's lowest
    /// waiting index.
    Object(Oid),
    /// The failure names no object, so the batch is verified again one
    /// object at a time; it then lands where a batch of one would fail,
    /// independent of how admission grouped objects into batches.
    RetrySingly,
    /// An unnamed failure of a single object belongs to that object.
    Only,
}

impl BatchFailure {
    pub(super) const fn of(batch_len: usize, named: Option<Oid>) -> Self {
        match named {
            Some(oid) => Self::Object(oid),
            None if batch_len == 1 => Self::Only,
            None => Self::RetrySingly,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_lowest_index_wins_in_any_order() {
        let mut failure = LowestFailure::default();
        assert!(failure.record(3, "third"));
        assert!(failure.record(1, "first"));
        assert!(!failure.record(2, "second"));
        assert_eq!(failure.frontier(), Some(1));
        assert!(failure.excludes(1) && !failure.excludes(0));
        assert_eq!(failure.take_or(|| "cancelled"), "first");
        assert_eq!(failure.take_or(|| "cancelled"), "cancelled");
    }

    #[test]
    fn unnamed_batch_failures_are_retried_singly() {
        let oid = Oid::from_bytes([1; 32]);
        assert_eq!(BatchFailure::of(5, Some(oid)), BatchFailure::Object(oid));
        assert_eq!(BatchFailure::of(5, None), BatchFailure::RetrySingly);
        assert_eq!(BatchFailure::of(1, None), BatchFailure::Only);
    }
}
