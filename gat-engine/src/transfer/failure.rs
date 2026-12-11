//! Failure bookkeeping shared by the streaming coordinators.

use gat_core::oid::Oid;

/// Whether a failure outranks others when a pipeline chooses which one to
/// report.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub(super) enum Severity {
    /// Must reach every caller, including one that tolerates remote
    /// failures: local failures and cancellation.
    Local,
    /// Lies with a remote; a best-effort caller may ignore it.
    Remote,
}

/// A stopping pipeline's failure bookkeeping.
///
/// The frontier is the lowest failing input index of any severity. Objects
/// at or past it are no longer started, and the pipeline still finishes
/// every object before it, so which objects fail before the frontier is
/// independent of completion order.
///
/// The reported failure is the lowest-index failure of the most severe
/// [`Severity`] recorded: a remote failure never hides a local one, even one
/// past the frontier from an object that had already started. When every
/// failure has one severity, it is the frontier's failure.
pub(super) struct LowestFailure<E> {
    frontier: Option<usize>,
    reported: Option<(Severity, usize, E)>,
}

impl<E> Default for LowestFailure<E> {
    fn default() -> Self {
        Self {
            frontier: None,
            reported: None,
        }
    }
}

impl<E> LowestFailure<E> {
    /// Records `error` for `index` for a pipeline that ranks every failure
    /// alike, so the frontier's failure is reported; see
    /// [`Self::record_ranked`].
    pub(super) fn record(&mut self, index: usize, error: E) -> bool {
        self.record_ranked(index, Severity::Local, error)
    }

    /// Records `error` for `index` and reports whether it moved the frontier
    /// earlier.
    pub(super) fn record_ranked(&mut self, index: usize, severity: Severity, error: E) -> bool {
        let reported = self
            .reported
            .as_ref()
            .is_none_or(|(current, at, _)| (severity, index) < (*current, *at));
        if reported {
            self.reported = Some((severity, index, error));
        }
        let earlier = self.frontier.is_none_or(|frontier| index < frontier);
        if earlier {
            self.frontier = Some(index);
        }
        earlier
    }

    /// The index of the earliest failure.
    pub(super) const fn frontier(&self) -> Option<usize> {
        self.frontier
    }

    pub(super) const fn is_set(&self) -> bool {
        self.frontier.is_some()
    }

    /// Whether `index` is at or past the earliest failure.
    pub(super) fn excludes(&self, index: usize) -> bool {
        self.frontier.is_some_and(|frontier| index >= frontier)
    }

    /// The reported failure, or `cancelled()` when the pipeline stopped
    /// because the operation was cancelled.
    pub(super) fn take_or(&mut self, cancelled: impl FnOnce() -> E) -> E {
        self.frontier = None;
        self.reported
            .take()
            .map_or_else(cancelled, |(_, _, error)| error)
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

    /// A local failure is reported over a remote one at any index and in
    /// either recording order, while the frontier stays the lowest failing
    /// index of either severity.
    #[test]
    fn a_local_failure_outranks_remote_failures_in_any_order() {
        type Recorded = (usize, Severity, &'static str);
        let cases: [(&[Recorded], &str); 4] = [
            (
                &[
                    (1, Severity::Remote, "remote"),
                    (2, Severity::Local, "local"),
                ],
                "local",
            ),
            (
                &[
                    (2, Severity::Local, "local"),
                    (1, Severity::Remote, "remote"),
                ],
                "local",
            ),
            (
                &[
                    (1, Severity::Remote, "remote"),
                    (3, Severity::Local, "later local"),
                    (2, Severity::Local, "earlier local"),
                ],
                "earlier local",
            ),
            (
                &[
                    (2, Severity::Remote, "later remote"),
                    (1, Severity::Remote, "earlier remote"),
                ],
                "earlier remote",
            ),
        ];
        for (recorded, reported) in cases {
            let mut failure = LowestFailure::default();
            for (index, severity, error) in recorded {
                failure.record_ranked(*index, *severity, *error);
            }
            assert_eq!(failure.frontier(), Some(1), "{recorded:?}");
            assert_eq!(failure.take_or(|| "cancelled"), reported, "{recorded:?}");
        }
    }

    #[test]
    fn unnamed_batch_failures_are_retried_singly() {
        let oid = Oid::from_bytes([1; 32]);
        assert_eq!(BatchFailure::of(5, Some(oid)), BatchFailure::Object(oid));
        assert_eq!(BatchFailure::of(5, None), BatchFailure::RetrySingly);
        assert_eq!(BatchFailure::of(1, None), BatchFailure::Only);
    }
}
