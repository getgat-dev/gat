//! `gat.lock` on-disk persistence: flat/sharded
//! shape detection, full and incremental writes, atomic file publication,
//! stat-first canonical desired-state identity observation, and
//! crash-safe reshape/recovery for the `gat.lock`/`gat.lock/` shard-
//! directory layout.
//!
//! `Entry`/`Lock`, semantic mutations, merge behavior, and pure errors live
//! in `gat_core::lock`. This module exposes opaque I/O capabilities and owns
//! physical persistence, reshape, observation, and errors with filesystem
//! context. Validated codec cooperation remains crate-private.

mod error;

use crate::file_state::StatProof;
use gat_core::lock::CanonicalDesiredIdentity;
use gat_core::lock::validated::ValidatedLockFile;
use std::path::Path;

pub use error::{
    LockDomainError, LockError, MalformedRowReason, OnDiskKind, PersistenceError, Result,
};

pub(crate) use gat_core::lock::validated::validate_sorted_paths;
pub(crate) use gat_core::lock::{Entry, EntryRef, Lock, VERSION};

mod identity;
mod maintenance;
mod persistence;
mod reshape_record;
mod validated;

pub use gat_core::lock::{LockShardId, LockShardLevels, ShardContentIdentity};
#[cfg(any(test, feature = "test-support"))]
pub use identity::hash_shard_bytes;
#[cfg(any(test, feature = "test-support"))]
pub use identity::race_test_hooks;
#[cfg(test)]
pub(crate) use identity::resolve_shard_identity;
#[cfg(any(test, feature = "test-support"))]
pub use identity::test_support as identity_test_support;
pub(crate) use identity::{
    ShardIdentityResolution, current_desired_identity, current_desired_identity_with_prior,
};
pub use maintenance::{
    CandidateInvalidReason, LiveLockInvalidReason, LiveLockState, LockMaintenanceState,
    PreparedReshapeState, PreparedReshapeStatus, RecoveryCandidateOutcome, RecoveryCandidateState,
    ReshapeTransactionKind, ReshapeTransactionState,
};

#[cfg(any(test, feature = "test-support"))]
pub use persistence::simulate_crash_after_first_rename;
#[cfg(any(test, feature = "test-support"))]
pub use persistence::test_support as flat_publish_test_support;
pub(crate) use persistence::{
    CheckoutPaths, EvidenceRows, FullShardEvidence, ObservedShards, PathSummary, ResidentShard,
    merged_paths, merged_rows, retain_shard,
};
pub use persistence::{CompletedLockReshape, LiveLockOids, LockWriteGuard, PendingLockReshape};
pub use persistence::{ReshapeRecoveryChoice, shard_levels_for_ids};
pub(crate) use persistence::{ShardEvidence, SparsePublication, SparseShardPublish};
pub use validated::ValidatedLock;
pub(crate) use validated::{DecodedShard, merged_entries};

/// A selection from a single ordered file needs no global merge. Other
/// layouts keep their complete lock until after cross-file validation.
pub(crate) enum LockListing {
    Complete(ValidatedLock),
    Selected {
        total: usize,
        batches: Vec<gat_core::lock::EntryBuffer>,
    },
}

/// The lock-persistence façade: a stateless, zero-sized type whose
/// associated functions are the only entry points callers outside this
/// module use, mirroring [`crate::config::ConfigStore`]. Physical shape,
/// shard paths, and reshape transactions stay internal.
#[derive(Debug, Clone, Copy)]
pub struct LockStore;

impl LockStore {
    /// Whether the live lock is a directory of shard files. This picks a way to
    /// read it and proves nothing about its contents.
    #[must_use]
    pub(crate) fn is_directory(layout: &crate::RepositoryLayout) -> bool {
        std::fs::symlink_metadata(layout.root_path().join("gat.lock"))
            .is_ok_and(|metadata| metadata.is_dir())
    }

    /// Validate the complete repository lock before exposing borrowed rows.
    /// A repository without a lock yields an empty view. Files that change
    /// around the read never combine two generations, so the caller need not
    /// hold the repository lock.
    pub fn read_repository(layout: &crate::RepositoryLayout) -> Result<ValidatedLock> {
        persistence::read(layout.root_path())
    }

    /// Read a lock for a checkout plan without building the mirror. Apply
    /// the same worktree restrictions as a refresh, without hashing the files.
    pub fn read_for_checkout(layout: &crate::RepositoryLayout) -> Result<ValidatedLock> {
        let lock = Self::read_repository(layout)?;
        for (_, file) in &lock.files {
            validated::check_worktree_paths(file)?;
        }
        Ok(lock)
    }

    pub(crate) fn read_listing(
        layout: &crate::RepositoryLayout,
        selection: &gat_core::selection::Selection,
        limit: Option<usize>,
        is_cancelled: impl Fn() -> bool,
    ) -> Result<Option<LockListing>> {
        if limit.is_none() && selection.is_unrestricted() {
            return Self::read_repository(layout).map(|lock| Some(LockListing::Complete(lock)));
        }
        persistence::read_listing(layout.root_path(), selection, limit, is_cancelled)
    }

    /// As [`Self::read_repository`], with the evidence of every file.
    pub(crate) fn observe_unlocked(root: &Path) -> Result<(Vec<ShardEvidence>, ValidatedLock)> {
        persistence::settled(root, || {
            persistence::observe_shards(root, |_| None).map(ObservedShards::into_lock)
        })
    }

    /// Whether the live lock consists of exactly `count` files whose stats
    /// all match their recorded proofs. Reads no file.
    pub(crate) fn matches_proofs(
        root: &Path,
        count: usize,
        recorded: impl Fn(LockShardId) -> Option<StatProof>,
    ) -> Result<bool> {
        let files = persistence::shard_stats(root)?;
        Ok(files.len() == count
            && files.into_iter().all(|(id, live)| {
                live.zip(recorded(id))
                    .is_some_and(|(live, recorded)| live.matches(&recorded))
            }))
    }

    /// Use the contents of a known shard from the checkout only if its
    /// bytes still match the exact generation the caller observed. This is
    /// a possible source of those rows, never a new observation of the lock.
    pub(crate) fn verified_shard(
        root: &Path,
        id: LockShardId,
        proof: StatProof,
        expected: ShardContentIdentity,
    ) -> Option<ValidatedLockFile<'static>> {
        let mut bytes = Vec::new();
        Self::read_verified(root, id, proof, expected, &mut bytes)?;
        ValidatedLockFile::from_owned(String::from_utf8(bytes).ok()?).ok()
    }

    /// Recover a complete, already certified generation. Only an exact
    /// match for every member of the pinned catalog can reuse the original
    /// placement and cross-file checks. Discard a partial match in full.
    pub(crate) fn verified_lock(
        root: &Path,
        mut shards: Vec<(LockShardId, StatProof, ShardContentIdentity)>,
        expected: CanonicalDesiredIdentity,
        is_cancelled: impl Fn() -> bool + Sync,
    ) -> Option<ValidatedLock> {
        use rayon::prelude::*;

        let identity = shards
            .iter()
            .fold(CanonicalDesiredIdentity::empty(), |sum, &(id, _, hash)| {
                sum.toggle_shard(id, &hash)
            });
        if identity != expected {
            return None;
        }
        shards.sort_unstable_by_key(|&(id, ..)| id);
        let files = shards
            .into_par_iter()
            .map_init(Vec::new, |bytes, (id, proof, hash)| {
                if is_cancelled() {
                    return None;
                }
                Self::read_verified(root, id, proof, hash, bytes)?;
                let view =
                    ValidatedLockFile::parse_compact(std::str::from_utf8(bytes).ok()?).ok()?;
                Some((id, view))
            })
            .collect::<Option<_>>()?;
        Some(ValidatedLock { files })
    }

    fn read_verified(
        root: &Path,
        id: LockShardId,
        proof: StatProof,
        expected: ShardContentIdentity,
        bytes: &mut Vec<u8>,
    ) -> Option<()> {
        use crate::file_state::{observe_regular_file_no_follow, read_bounded};

        let mut paths = CheckoutPaths::new(root);
        let path = paths.candidate(id)?;
        if !observe_regular_file_no_follow(path)?.matches(&proof) {
            return None;
        }
        let file = std::fs::File::open(path).ok()?;
        (read_bounded(file, proof.size, bytes)? == proof.size
            && identity::hash_shard_bytes(bytes) == expected)
            .then_some(())
    }

    /// Load and fully validate the logical lock, independent of its
    /// physical flat or sharded representation.
    pub fn load_repository(layout: &crate::RepositoryLayout) -> Result<Lock> {
        persistence::load(layout.root_path())
    }

    /// Whether the working tree has a live `gat.lock` entry of any shape.
    /// One `lstat`; neither reads nor validates the lock.
    pub fn repository_lock_present(layout: &crate::RepositoryLayout) -> Result<bool> {
        persistence::is_present(&layout.root_path().join("gat.lock"))
    }

    #[cfg(test)]
    pub(crate) fn load_all(root: &Path) -> Result<Lock> {
        persistence::load(root)
    }

    /// Read one arbitrary lock document without parsing it. A missing file is
    /// an error.
    pub fn read_document(path: &Path) -> Result<String> {
        persistence::read_document(path)
    }

    /// Atomically publish one self-contained lock document at an arbitrary
    /// path, such as the `%A` file supplied by Git's merge-driver protocol.
    /// Reject duplicate paths and file/directory conflicts before any write.
    pub fn publish_file_atomic(lock: &Lock, path: &Path) -> Result<()> {
        persistence::save_file_atomic(&lock.validated_entries()?, path)
    }

    /// Borrow selected rows after validating the whole lock. When an exact
    /// path exists, only that row reaches `keep`. Otherwise the path might
    /// name a directory, so `keep` decides for every row in path order.
    /// Use [`Entry::from`] to retain a row after the callback returns.
    pub fn visit_repository(
        layout: &crate::RepositoryLayout,
        exact_path: Option<&gat_core::lexical_path::GatPath>,
        keep: impl Fn(&str) -> bool,
        visit: impl FnMut(EntryRef<'_>) -> Result<()>,
    ) -> Result<()> {
        persistence::visit_lock_rows_validated(
            layout.root_path(),
            exact_path.map(gat_core::lexical_path::GatPath::as_borrowed),
            keep,
            visit,
        )
    }

    /// Make the last publication survive a power loss. Publishing syncs only
    /// file contents, so a caller that durably records it must do this first.
    ///
    /// # Errors
    /// Fails if a directory of the live lock cannot be read or synced.
    pub fn sync_repository(layout: &crate::RepositoryLayout) -> Result<()> {
        persistence::sync_live(layout.root_path())
    }

    /// Publish the complete logical lock at the configured shard depth,
    /// returning the evidence of every file for the I/O-owned desired-state
    /// mirror to consume without rereading files. Physical shape selection and any
    /// required reshape remain internal. Validate the complete path set
    /// before writing or reshaping, including conflicts between paths that
    /// would land in different shards.
    pub(crate) fn publish_complete_with_evidence<'lock>(
        layout: &crate::RepositoryLayout,
        lock: &'lock Lock,
        shard_levels: LockShardLevels,
    ) -> Result<Vec<FullShardEvidence<'lock>>> {
        persistence::publish_complete_with_evidence(layout, lock.validated_entries()?, shard_levels)
    }

    /// Prepare a reshape when the current physical representation differs
    /// from `target`, without exposing the observed shape or transaction
    /// paths. The common missing/matching path acquires no repository lock
    /// and performs no complete lock load.
    pub fn begin_repository_reshape(
        layout: &crate::RepositoryLayout,
        target: LockShardLevels,
    ) -> Result<Option<PendingLockReshape>> {
        persistence::begin_reshape(layout, target)
    }

    /// The shape of the live lock, or `None` if nothing is tracked.
    ///
    /// # Errors
    /// Fails if the lock cannot be read or an interrupted reshape moved it.
    pub fn current_repository_shard_levels(
        layout: &crate::RepositoryLayout,
    ) -> Result<Option<LockShardLevels>> {
        persistence::on_disk_shape(layout.root_path())
    }

    /// Inspect the live lock and interrupted reshapes. The validated desired
    /// set is empty for an absent lock and unavailable for an invalid lock
    /// or a missing live path during an interrupted reshape.
    pub fn inspect_repository(
        layout: &crate::RepositoryLayout,
    ) -> Result<(LockMaintenanceState, Option<ValidatedLock>)> {
        maintenance::inspect(layout.root_path())
    }

    /// Recover an inspected reshape transaction by semantic ID.
    pub fn recover_repository_reshape(
        layout: &crate::RepositoryLayout,
        transaction_id: &str,
        choice: ReshapeRecoveryChoice,
    ) -> Result<()> {
        persistence::recover_prepared_reshape(layout.root_path(), transaction_id, choice)
    }

    /// Remove reshape scratch proven safe to discard.
    pub fn clean_repository_reshape_scratch(layout: &crate::RepositoryLayout) -> Result<usize> {
        persistence::clean_disposable_reshape_scratch(layout.root_path())
    }

    /// Observe all live lock shards using the caller's prior identity and proof,
    /// retaining physical shard discovery and paths inside `gat-io`.
    pub(crate) fn observe_shards(
        root: &Path,
        prior_for: impl Fn(LockShardId) -> Option<(ShardContentIdentity, Option<StatProof>)> + Sync,
    ) -> Result<ObservedShards> {
        persistence::observe_shards(root, prior_for)
    }

    /// Observe and validate the complete live lock once, retaining the
    /// resulting physical evidence inside the I/O crate.
    pub(crate) fn observe_full_with_evidence(
        root: &Path,
    ) -> Result<Vec<FullShardEvidence<'static>>> {
        persistence::observe_full_lock_with_evidence(root)
    }

    /// Acquire the repo-wide lock and resolve whether the live shape allows
    /// [incremental publication](LockWriteGuard::can_publish_incrementally)
    /// at `target`, which the caller resolved from the configuration.
    pub(crate) fn acquire_matching_shape(
        layout: &crate::RepositoryLayout,
        target: LockShardLevels,
    ) -> Result<LockWriteGuard> {
        persistence::acquire_matching_shape(layout, target)
    }

    /// Begin rewriting individual shards of a sharded lock. Kept crate-private
    /// because the state store is the sole consumer of the physical rows,
    /// prior proofs, and publication evidence.
    pub(crate) fn begin_sparse_publication(
        layout: &crate::RepositoryLayout,
    ) -> Result<SparsePublication> {
        SparsePublication::begin(layout)
    }

    /// Stream the complete flat desired state into one publication. This is
    /// crate-private so only the `SQLite` state store can bridge its ordered
    /// cursor into the physical writer.
    pub(crate) fn publish_flat_streaming(
        layout: &crate::RepositoryLayout,
        visit_rows: impl FnOnce(&mut dyn FnMut(EntryRef<'_>) -> Result<()>) -> Result<()>,
    ) -> Result<SparseShardPublish> {
        persistence::publish_flat_streaming(layout, visit_rows)
    }
}

/// Test-only instrumentation for source reads, certification and merge work.
#[cfg(any(test, feature = "test-support"))]
pub mod test_support {
    use std::cell::Cell;

    /// Round-trip a fixture through the production lock codec.
    ///
    /// # Panics
    /// Panics if the fixture is not a valid single-file lock.
    #[must_use]
    pub fn validated_lock(lock: &super::Lock) -> super::ValidatedLock {
        gat_core::lock::validated::ValidatedLockFile::from_owned(lock.to_string())
            .expect("valid lock fixture")
            .into()
    }

    /// Acquire the production shape-selection guard for cross-layer
    /// synchronization characterization without publishing the raw-path
    /// constructor as a normal I/O capability.
    pub fn acquire_matching_shape(
        layout: &crate::RepositoryLayout,
        target: super::LockShardLevels,
    ) -> super::Result<super::LockWriteGuard> {
        super::LockStore::acquire_matching_shape(layout, target)
    }

    /// Replace the live lock files at `shard_levels` without touching the
    /// desired-state mirror, as an external writer such as a Git checkout
    /// does. Seed ordinary fixtures through
    /// `StateStore::publish_repository_for_test` instead.
    pub fn write_lock_externally(
        layout: &crate::RepositoryLayout,
        lock: &super::Lock,
        shard_levels: super::LockShardLevels,
    ) -> super::Result<()> {
        super::LockStore::publish_complete_with_evidence(layout, lock, shard_levels).map(drop)
    }

    #[cfg(unix)]
    pub fn shard_inodes(
        layout: &crate::RepositoryLayout,
    ) -> super::Result<std::collections::HashMap<super::LockShardId, u64>> {
        use std::os::unix::fs::MetadataExt;

        super::persistence::list_shard_files(layout.root_path())?
            .into_iter()
            .map(|shard| {
                std::fs::metadata(&shard.full_path)
                    .map(|metadata| (shard.shard_id, metadata.ino()))
                    .map_err(|source| super::LockError::io("reading", &shard.full_path, source))
            })
            .collect()
    }

    thread_local! {
        static MERGE_HEAD_COMPARISONS: Cell<usize> = const { Cell::new(0) };
        static FULL_SHARD_TEXT_READS: Cell<usize> = const { Cell::new(0) };
        static RENDER_ENTRIES_CALLS: Cell<usize> = const { Cell::new(0) };
        static FULL_LOCK_EVIDENCE_SHARD_READS: Cell<usize> = const { Cell::new(0) };
        static RESHAPE_FULL_LOADS: Cell<usize> = const { Cell::new(0) };
        static SHARD_STAT_PASSES: Cell<usize> = const { Cell::new(0) };
    }

    pub fn record_render_entries_call() {
        RENDER_ENTRIES_CALLS.with(|c| c.set(c.get() + 1));
    }

    pub fn render_entries_calls() -> usize {
        RENDER_ENTRIES_CALLS.with(Cell::get)
    }

    pub fn record_full_lock_evidence_shard_read() {
        FULL_LOCK_EVIDENCE_SHARD_READS.with(|c| c.set(c.get() + 1));
    }

    pub fn full_lock_evidence_shard_reads() -> usize {
        FULL_LOCK_EVIDENCE_SHARD_READS.with(Cell::get)
    }

    pub fn record_reshape_full_load() {
        RESHAPE_FULL_LOADS.with(|c| c.set(c.get() + 1));
    }

    pub fn reshape_full_loads() -> usize {
        RESHAPE_FULL_LOADS.with(Cell::get)
    }

    pub fn record_shard_stat_pass() {
        SHARD_STAT_PASSES.with(|c| c.set(c.get() + 1));
    }

    /// Passes on this thread that took the stat of every live lock file.
    pub fn shard_stat_passes() -> usize {
        SHARD_STAT_PASSES.with(Cell::get)
    }

    #[must_use]
    pub fn file_validation_parses() -> usize {
        gat_core::lock::test_probes::file_validation_parses()
    }

    pub fn record_merge_head_comparison() {
        MERGE_HEAD_COMPARISONS.with(|c| c.set(c.get() + 1));
    }

    pub fn merge_head_comparisons() -> usize {
        MERGE_HEAD_COMPARISONS.with(Cell::get)
    }

    pub fn record_full_shard_text_read() {
        FULL_SHARD_TEXT_READS.with(|c| c.set(c.get() + 1));
    }

    pub fn full_shard_text_reads() -> usize {
        FULL_SHARD_TEXT_READS.with(Cell::get)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn gp(path: &str) -> gat_core::lexical_path::GatPath {
        gat_core::lexical_path::GatPath::parse_canonical(path.trim_end_matches('/')).unwrap()
    }

    fn oid(hex: &str) -> gat_core::oid::Oid {
        gat_core::oid::Oid::from_hex(hex).unwrap()
    }

    #[test]
    fn evidence_publication_rejects_invalid_entries_before_writing() {
        let tmp = tempfile::tempdir().unwrap();
        let layout = crate::RepositoryLayout::at(tmp.path().to_path_buf());
        let lock = Lock {
            entries: ["a", "a-", "a/b"]
                .into_iter()
                .map(|path| Entry {
                    path: gp(path),
                    oid: gat_core::oid::Oid::from_bytes([1; 32]),
                })
                .collect(),
        };
        assert!(
            LockStore::publish_complete_with_evidence(&layout, &lock, LockShardLevels::FLAT)
                .is_err()
        );
        assert!(!tmp.path().join("gat.lock").exists());
    }

    #[test]
    fn save_file_atomic_roundtrips_escaped_entry() {
        let tmp = tempfile::tempdir().unwrap();
        let mut lock = Lock::default();
        lock.entries.push(Entry {
            path: gp("data/fi\t\n\r\"le.bin"),
            oid: oid(&"a".repeat(64)),
        });
        let path = tmp.path().join("gat.lock");
        LockStore::publish_file_atomic(&lock, &path).unwrap();
        assert_eq!(
            Lock::parse(&std::fs::read_to_string(path).unwrap()).unwrap(),
            lock
        );
    }
}
