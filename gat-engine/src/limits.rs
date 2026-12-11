//! Typed execution-resource limits. Public network settings derive every remote
//! concurrency bound; internal memory bounds remain subsystem-owned.
//!
//! Memory bounds limit in-flight transfer obligations and reconciliation
//! actions independently of network concurrency. Retuning them must not
//! change request admission, and they remain separate from the storage
//! layer's verification windows and proof transaction chunks. Global and
//! per-remote admission limits derive together from the public request budget.
//!
//! Every field is a [`NonZeroUsize`] because each is used as a chunk size or
//! semaphore capacity, where zero would panic or mean "nothing runs".
//! Fields are grouped by resource domain ([`TransferLimits`], [`SyncLimits`],
//! [`RemoteLimits`]) so identically typed bounds cannot be swapped across
//! domains and each consumer depends only on the group it uses.
use std::num::NonZeroUsize;

/// Maximum blocking transfer tasks admitted by one operation. This overlaps
/// filesystem waits independently of CPU parallelism; remote job and payload
/// budgets can impose tighter concurrency limits. The CLI uses the same
/// capacity for its blocking pool to avoid a second, smaller worker ceiling.
pub const LOCAL_TRANSFER_CONCURRENCY: NonZeroUsize = NonZeroUsize::new(128).unwrap();

/// Bounds on streamed transfer coordination (push, fetch, remote status).
/// Repair attempts a caller-supplied list instead: what it retains is
/// proportional to that list, and it persists proofs in bounded batches.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct TransferLimits {
    /// How many admitted obligations a transfer coordinator retains at once:
    /// the span from the oldest unfinished obligation to the newest admitted
    /// one. The selection walk admits another obligation whenever the oldest
    /// ones retire, so this bounds retained metadata, not remote concurrency.
    pub in_flight: NonZeroUsize,
}

/// Independently-tunable sync/reconciliation resource bounds.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SyncLimits {
    /// How many dirty/pending rows a bounded, re-runnable mutating
    /// `Validation::TrustState` sync action batch processes at once.
    /// Independent of [`Self::merge_window`] below; retuning one must never
    /// implicitly retune the other.
    pub dirty_window: NonZeroUsize,
    /// How many buffered desired/materialized merge rows (resolved or
    /// still cache-pending) reconciliation planning's
    /// `MergeBuffer` accumulates before draining them to the sink,
    /// independent of [`Self::dirty_window`] and the cache verification
    /// window owned by `gat-io`.
    pub merge_window: NonZeroUsize,
}

/// One global and per-remote concurrency budget.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RemoteConcurrency {
    pub global: NonZeroUsize,
    pub per_remote: NonZeroUsize,
}

impl RemoteConcurrency {
    #[cfg(any(test, feature = "test-support"))]
    fn new(global: usize, per_remote: usize, name: &str) -> Self {
        Self {
            global: NonZeroUsize::new(global)
                .unwrap_or_else(|| panic!("{name}_global must be positive")),
            per_remote: NonZeroUsize::new(per_remote)
                .unwrap_or_else(|| panic!("{name}_per_remote must be positive")),
        }
    }
}

/// Independently-tunable remote-I/O concurrency bounds by work class.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RemoteLimits {
    /// Lightweight object-presence probes.
    pub presence: RemoteConcurrency,
    /// Object reads, writes, and repairs.
    pub transfer: RemoteConcurrency,
    /// Aggregate physical HTTP requests shared by all network remotes in
    /// one operation, beneath logical object-job concurrency.
    pub physical_requests: NonZeroUsize,
}

/// Work-admission bounds shared by local and remote garbage collection.
/// Reachability and remote candidates use memory proportional to unique OIDs;
/// these limits do not impose a total memory bound.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct GcLimits {
    /// Number of explicit peer repositories inspected concurrently during
    /// garbage collection.
    pub repository_concurrency: NonZeroUsize,
    /// Limits specific to remote garbage collection.
    pub remote: RemoteGcLimits,
}

/// Bounds for remote garbage-collection work that does not run through an
/// operation's desired-state session.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RemoteGcLimits {
    /// Aggregate physical HTTP requests for the remote-GC client.
    pub physical_requests: NonZeroUsize,
}

impl Default for GcLimits {
    fn default() -> Self {
        Self {
            // Peer inspection parallelism is internal execution policy.
            repository_concurrency: NonZeroUsize::new(4).unwrap(),
            remote: RemoteGcLimits::default(),
        }
    }
}

impl Default for RemoteGcLimits {
    fn default() -> Self {
        Self {
            physical_requests: gat_core::settings::NetworkOptions::default()
                .request_concurrency
                .capacity(),
        }
    }
}

/// Execution bounds with named, nonzero fields for each resource domain.
/// Customize fields on [`Self::default`] to retain unrelated production bounds.
/// Raw positional construction is reserved for test fixtures.
///
/// ```compile_fail
/// use gat_engine::ExecutionLimits;
/// let _ = ExecutionLimits::with_remote_limits(0, 1, 1, ExecutionLimits::default().remote);
/// ```
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ExecutionLimits {
    pub transfer: TransferLimits,
    pub sync: SyncLimits,
    pub remote: RemoteLimits,
}

impl Default for ExecutionLimits {
    fn default() -> Self {
        Self::from_network(gat_core::settings::NetworkOptions::default())
    }
}

impl ExecutionLimits {
    /// Test fixture convenience for memory and concurrency bounds. Production
    /// callers customize the named, nonzero fields instead. The global budget
    /// independently caps aggregate work, including when a per-remote limit
    /// is larger than the global limit.
    ///
    /// # Panics
    /// Panics if any memory or concurrency limit is zero.
    #[must_use]
    #[cfg(any(test, feature = "test-support"))]
    pub fn for_test(
        transfer_in_flight: usize,
        sync_dirty_window: usize,
        sync_merge_window: usize,
        remote_global: usize,
        remote_per_remote: usize,
    ) -> Self {
        Self {
            transfer: TransferLimits {
                in_flight: NonZeroUsize::new(transfer_in_flight)
                    .expect("transfer_in_flight must be positive"),
            },
            sync: SyncLimits {
                dirty_window: NonZeroUsize::new(sync_dirty_window)
                    .expect("sync_dirty_window must be positive"),
                merge_window: NonZeroUsize::new(sync_merge_window)
                    .expect("sync_merge_window must be positive"),
            },
            remote: RemoteLimits {
                presence: RemoteConcurrency::new(
                    remote_global,
                    remote_per_remote,
                    "remote_presence",
                ),
                transfer: RemoteConcurrency::new(
                    remote_global,
                    remote_per_remote,
                    "remote_transfer",
                ),
                physical_requests: NonZeroUsize::new(128)
                    .expect("physical request limit must be positive"),
            },
        }
    }

    /// # Panics
    /// Panics if any memory bound is zero.
    #[must_use]
    const fn with_remote_limits(
        transfer_in_flight: usize,
        sync_dirty_window: usize,
        sync_merge_window: usize,
        remote: RemoteLimits,
    ) -> Self {
        Self {
            transfer: TransferLimits {
                in_flight: NonZeroUsize::new(transfer_in_flight)
                    .expect("transfer_in_flight must be positive"),
            },
            sync: SyncLimits {
                dirty_window: NonZeroUsize::new(sync_dirty_window)
                    .expect("sync_dirty_window must be positive"),
                merge_window: NonZeroUsize::new(sync_merge_window)
                    .expect("sync_merge_window must be positive"),
            },
            remote,
        }
    }

    /// Deliberately tiny limits for structural tests that need to force
    /// repeated refills / concurrency bounds without huge fixtures.
    #[cfg(any(test, feature = "test-support"))]
    #[must_use]
    #[allow(
        clippy::missing_panics_doc,
        reason = "All test limits are positive constants"
    )]
    pub fn tiny() -> Self {
        Self::with_remote_limits(
            2,
            2,
            2,
            RemoteLimits {
                presence: RemoteConcurrency::new(2, 1, "remote_presence"),
                transfer: RemoteConcurrency::new(2, 1, "remote_transfer"),
                physical_requests: NonZeroUsize::new(2)
                    .expect("physical request limit must be positive"),
            },
        )
    }
}

impl ExecutionLimits {
    pub(crate) const fn from_network(options: gat_core::settings::NetworkOptions) -> Self {
        let global = options.request_concurrency.capacity();
        let per_remote =
            NonZeroUsize::new(global.get().div_ceil(2)).expect("positive derived capacity");
        let concurrency = RemoteConcurrency { global, per_remote };
        Self::with_remote_limits(
            1024,
            10_000,
            4096,
            RemoteLimits {
                presence: concurrency,
                transfer: concurrency,
                physical_requests: global,
            },
        )
    }
}
#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_remote_budget_is_derived_from_request_concurrency() {
        for request_limit in [1, 2, 3, 65535] {
            let options = gat_core::settings::NetworkOptions {
                request_concurrency: gat_core::settings::ConcurrencyLimit::new(request_limit)
                    .unwrap(),
                ..Default::default()
            };
            let limits = ExecutionLimits::from_network(options);
            assert_eq!(
                limits.remote.physical_requests.get(),
                request_limit as usize
            );
            assert_eq!(limits.remote.presence, limits.remote.transfer);
            assert_eq!(limits.remote.transfer.global.get(), request_limit as usize);
            assert_eq!(
                limits.remote.transfer.per_remote.get(),
                (request_limit as usize).div_ceil(2)
            );
        }
    }

    #[test]
    fn default_limits_match_the_configured_defaults() {
        let limits = ExecutionLimits::default();
        assert_eq!(limits.transfer.in_flight.get(), 1024);
        assert_eq!(limits.sync.dirty_window.get(), 10_000);
        assert_eq!(limits.sync.merge_window.get(), 4096);
        assert_eq!(limits.remote.presence.global.get(), 256);
        assert_eq!(limits.remote.presence.per_remote.get(), 128);
        assert_eq!(limits.remote.transfer.global.get(), 256);
        assert_eq!(limits.remote.transfer.per_remote.get(), 128);
        assert_eq!(limits.remote.physical_requests.get(), 256);
    }

    #[test]
    fn tiny_limits_are_small_and_distinct_per_field() {
        let limits = ExecutionLimits::tiny();
        assert!(limits.transfer.in_flight < ExecutionLimits::default().transfer.in_flight);
        assert!(limits.remote.presence.global.get() >= 1);
        assert!(limits.remote.presence.per_remote.get() >= 1);
        assert!(limits.remote.transfer.global.get() >= 1);
        assert!(limits.remote.transfer.per_remote.get() >= 1);
        assert!(
            limits.remote.physical_requests < ExecutionLimits::default().remote.physical_requests
        );
        assert!(GcLimits::default().repository_concurrency.get() >= 1);
    }

    #[test]
    #[should_panic(expected = "transfer_in_flight must be positive")]
    fn fixture_rejects_a_zero_transfer_in_flight_limit_instead_of_silently_normalizing_it() {
        let _ = ExecutionLimits::for_test(0, 2, 2, 2, 1);
    }

    #[test]
    #[should_panic(expected = "remote_presence_per_remote must be positive")]
    fn fixture_rejects_a_zero_remote_per_remote_limit_instead_of_silently_normalizing_it() {
        let _ = ExecutionLimits::for_test(2, 2, 2, 2, 0);
    }
}
