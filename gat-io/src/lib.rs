//! Physical I/O capabilities for `gat`.
//!
//! `gat-io` owns everything that touches the filesystem, a real Git
//! repository, `SQLite`, or a remote object store: atomic file publication,
//! the repository-wide advisory lock, repository discovery/layout,
//! config-file persistence, `gat.lock` persistence, local content-addressed
//! storage, Git plumbing, and remote transfer. It depends only on `gat-core`
//! among workspace crates -- no `gat-engine`, `gat-command`, or root `gat`
//! types ever appear here.
//!
//! Implementation modules are private; callers use crate-root capabilities
//! such as [`LockStore`], [`ConfigStore`], [`StateStore`], [`CacheClient`],
//! [`RemoteClient`], and [`GitReader`].
//!
//! # Repository-bound paths
//!
//! Persistence, cache, Git, and worktree capabilities are created from one
//! [`RepositoryLayout`], so callers cannot combine unrelated roots, databases,
//! or lock files:
//!
//! ```
//! let layout = gat_io::RepositoryLayout::at(std::path::PathBuf::from("."));
//! let _worktree = layout.worktree_client();
//! ```
//!
//! The layout never reveals the physical paths it resolved.
//!
//! ```compile_fail,E0616
//! fn inspect(layout: &gat_io::RepositoryLayout) {
//!     let _ = &layout.root;
//! }
//! ```
//!
//! ```compile_fail,E0624
//! fn inspect(layout: &gat_io::RepositoryLayout) {
//!     let _ = layout.sync_lock_path();
//! }
//! ```
//!
//! ```compile_fail,E0616
//! fn inspect(root: &gat_io::CacheRoot) {
//!     let _ = &root.inner;
//! }
//! ```
//!
//! ```compile_fail,E0624
//! let _ = gat_io::CacheClient::open(std::path::PathBuf::from("objects"));
//! ```
//!
//! ```compile_fail,E0624
//! let _ = gat_io::WorktreeClient::new(std::path::Path::new("."));
//! ```
//!
//! ```compile_fail,E0616
//! fn inspect(prepared: &gat_io::PreparedGitRepository) {
//!     let _ = &prepared.reader;
//! }
//! ```
//!
//! # Opaque evidence
//!
//! Stat proofs and removal receipts are evidence that this crate observed or
//! changed a file. Callers can pass them back but cannot read or forge them.
//!
//! ```compile_fail,E0616
//! fn inspect(receipt: gat_io::RemovalReceipt) {
//!     let _ = receipt.path;
//! }
//! ```
//!
//! ```compile_fail,E0616
//! fn inspect(status: gat_io::WorktreeFileStatus) {
//!     let _ = status.evidence;
//! }
//! ```
//!
//! ```compile_fail,E0624
//! fn inspect(update: gat_io::GitIgnoreUpdate) {
//!     let _ = update.proof();
//! }
//! ```
//!
//! ```compile_fail,E0451
//! fn forge(path: gat_core::lexical_path::GatPath, oid: gat_core::oid::Oid) {
//!     let _ = gat_io::MaterializedRow { path, oid, proof: None };
//! }
//! ```
//!
//! ```compile_fail,E0616
//! fn decompose(mutation: gat_io::StateMutation) {
//!     let _ = mutation.0;
//! }
//! ```
//!
//! Lock-shape selection is an internal agreement between the lock and state
//! stores, not a public persistence protocol.
//!
//! ```compile_fail,E0624
//! let _ = gat_io::LockStore::acquire_matching_shape;
//! ```

mod advisory_lock;
mod atomic;
mod cache;
mod config;
mod database_health;
mod directory_sync;
mod env;
mod file_state;
mod gatignore;
mod git;
mod journal;
mod local_directory;
mod lock;
mod oid_filter;
mod remote;
mod repository_layout;
mod sql;
mod state;
mod worktree;

pub use atomic::{AtomicError, ConfigurationLock, RepoLock, write_atomic, write_atomic_if_absent};
pub use cache::{
    CacheClaim, CacheClient, CacheDatabaseHealth, CacheEnumerationError, CacheError, CacheIngest,
    CacheLease, CacheMaintenance, CacheMaintenanceError, CacheObjectOpenError, CacheObjectReader,
    CachePresence, CacheProofError, CachePublication, CacheRoot, CacheSweepDecision,
    CacheSweepStats, CacheVerificationFailure, CacheWriter, CompletedCacheVerification,
    DEFAULT_INGEST_STRATEGY, ExpectedIngest, FreshVerification, IngestStrategy,
    OBJECT_HASH_NAMESPACE, ObjectVerification, PreparedCacheVerification,
    PreparedFreshVerification, VERIFY_WINDOW, VerifiedCacheEntry, VerifiedCacheObject,
    object_key_oid, parse_object_key,
};
pub use config::{
    CONFIG_VERSION, ConfigDecodeError, ConfigError, ConfigFiles, ConfigRevision, ConfigStore,
    ConfigWriteError, ScopedConfigError, ScopedConfigWriteError,
};
pub use database_health::{DatabaseUnreadable, DbErrorSource, DbIntegrityFailure};
pub use env::{
    EnvironmentName, InputValueReason, InvocationInputError, InvocationInputs, TemplateResolver,
};
pub use file_state::FileStateError;
pub use gatignore::{GatIgnore, GatIgnoreError};
pub use git::{
    AddExclusion, AddExclusionReason, CloneHistory, GitCloneError, GitCloneErrorKind, GitDiscovery,
    GitDiscoveryError, GitDiscoveryErrorKind, GitHistoryError, GitHistoryErrorKind,
    GitIgnoreFileError, GitIgnoreMatcher, GitIgnoreObservation, GitIgnoreUpdate, GitIntegration,
    GitIntegrationError, GitIntegrationErrorKind, GitIntegrationStatus, GitLocation,
    GitLocationError, GitLocationKind, GitOpenError, GitProject, GitProjectError, GitReader,
    HistoryCoverage, LockSnapshot, LockSnapshotError, MergeAttributes, PrepareGitRepositoryError,
    PreparedGitRepository, ResolveCommitError, ResolveCommitErrorKind, SnapshotComparisonError,
    SnapshotShard, mutate_gitignore, parse_cli_date, parse_location, prepare_bare_repository,
    prepare_git_repository, read_gitignore,
};
pub use journal::mount::{
    MountJournal, MountJournalError, MountJournalValidationError, MountTxnChange, MountTxnPhase,
    MountTxnRecord,
};
pub use lock::{
    CandidateInvalidReason, CompletedLockReshape, LiveLockInvalidReason, LiveLockState,
    LockDomainError, LockError, LockMaintenanceState, LockStore, LockWriteGuard,
    MalformedRowReason, OnDiskKind, PendingLockReshape, PersistenceError, PreparedReshapeState,
    PreparedReshapeStatus, RecoveryCandidateOutcome, RecoveryCandidateState, ReshapeRecoveryChoice,
    ReshapeTransactionKind, ReshapeTransactionState, ValidatedLock,
};
pub use remote::{
    AbandonedUploads, AsyncRemoteWriter, DOWNLOAD_BUFFER_BYTES, FileDeleteBatch, FileDeleteOutcome,
    FileGc, FileObjectScan, FileReceiveError, FileUploadError, FileWriteError, FileWritePhase,
    InterpolateError, InvalidFileRemoteReason, OpenRemoteError, PreparedFilePresence,
    PreparedFileRead, PreparedFileWrite, PreparedObjectRead, PreparedObjectWrite,
    PreparedRemoteRead, PreparedRemoteWrite, RemoteAccessDenial, RemoteBackendError,
    RemoteCapability, RemoteClient, RemoteError, RemoteErrorClass, RemoteObjectLister, RemoteRead,
    RemoteRequestBudget, RemoteUnavailability, TRANSFER_CHUNK_SIZE, initialize_backends,
};
pub use repository_layout::{LayoutError, RepositoryLayout};

#[cfg(any(test, feature = "test-support"))]
#[doc(hidden)]
pub use git::{
    gitignore_test_support, lock_snapshot_test_support as git_lock_snapshot_test_support,
    test_support as git_test_support,
};
pub use state::{
    CheckoutRow, CheckoutRows, CheckoutSpellings, DesiredMutationOpenError, DesiredMutationSession,
    DesiredPublicationError, DesiredQuery, DesiredRefresh, DesiredRefreshError,
    DesiredStateOpenError, DesiredStateSession, DesiredWalk, EarlierCopies, GitIgnoreProof,
    GitIgnoreState, MaterializationPreparationError, MaterializedRow, MountMutationSession,
    MountReplayResult, ObservedDesired, PinnedDesired, PreparedMaterialization,
    PreparedRepositoryMove, RemovalCheck, StateDatabaseHealth, StateMaintenanceError,
    StateMutation, StateSqlError, StateSqlErrorKind, StateStore, StateStoreError,
    count_stale_sidecars, inspect_database, rebuild_atomically, remove_stale_sidecars,
};
pub use worktree::{
    CacheRepairBatch, EntryKind as WorktreeEntryKind, FileIdentity, FileRemoval,
    Materialization as WorktreeMaterialization, MovePathError, Obstruction as WorktreeObstruction,
    PendingMove, RecoveryEvidence, RecoveryMode, RecoverySources, RemovalReceipt, RemovePathError,
    RestoreMoveDestinationError, Retirement as WorktreeRetirement, RollbackMoveError,
    WorktreeBatch, WorktreeCheck, WorktreeCheckout, WorktreeClient, WorktreeFileStatus,
    WorktreeGuard, WorktreeMutationError, WorktreePathError, WorktreeSource, WorktreeStatusKind,
    WorktreeValidation,
};

#[cfg(any(test, feature = "test-support"))]
#[doc(hidden)]
pub use worktree::test_support as worktree_test_support;

#[cfg(any(test, feature = "test-support"))]
#[doc(hidden)]
#[cfg(any(test, feature = "test-support"))]
#[doc(hidden)]
pub use remote::test_support as remote_test_support;

#[cfg(any(test, feature = "test-support"))]
#[doc(hidden)]
pub use state::{
    create_stale_sidecar_for_test as state_create_stale_sidecar_for_test,
    current_schema_version_for_test as state_current_schema_version_for_test,
    load_materialized_for_test as state_load_materialized_for_test,
    materialized_row_has_proof_for_test as state_materialized_row_has_proof_for_test,
    materialized_row_proof_matches_path_for_test as state_materialized_row_proof_matches_path_for_test,
    record_materialized_for_test as state_record_materialized_for_test,
    repair_temp_count_for_test as state_repair_temp_count_for_test,
    reset_database_for_test as state_reset_database_for_test,
    set_schema_version_for_test as state_set_schema_version_for_test,
    shard_ids_for_test as state_shard_ids_for_test,
    shard_observation_for_test as state_shard_observation_for_test,
    test_support as state_test_support,
};

/// Result of an ordinary local cache operation.
pub type CacheResult<T> = cache::Result<T>;

#[cfg(any(test, feature = "test-support"))]
#[doc(hidden)]
pub use lock::{
    desired_identity_from_shards as lock_desired_identity_from_shards,
    flat_publish_test_support as lock_flat_publish_test_support,
    hash_shard_bytes as lock_hash_shard_bytes, identity_test_support as lock_identity_test_support,
    race_test_hooks as lock_race_test_hooks,
    simulate_crash_after_first_rename as simulate_lock_crash_after_first_rename,
    test_support as lock_test_support,
};

#[cfg(any(test, feature = "test-support"))]
#[doc(hidden)]
pub use cache::{
    Ingested, enumeration_test_support as cache_enumeration_test_support, hash_file_call_count,
    lease_test_support as cache_lease_test_support,
    object_test_support as cache_object_test_support,
    proof_test_support as cache_proof_test_support, race_test_hooks as cache_race_test_hooks,
    reset_sync_all_call_count as cache_reset_sync_all_call_count,
    sync_all_call_count as cache_sync_all_call_count, with_exclusive_hash_file_call_count,
};

#[cfg(any(test, feature = "test-support"))]
#[doc(hidden)]
pub mod cache_benchmark_support {
    pub use crate::cache::object::{ingest, ingest_file};
}

#[cfg(any(test, feature = "test-support"))]
#[doc(hidden)]
pub mod file_state_test_support {
    pub use crate::file_state::test_support::*;
}

#[cfg(any(test, feature = "test-support"))]
#[doc(hidden)]
pub mod atomic_test_support {
    pub use crate::atomic::test_support::*;
    pub use crate::atomic::{RepoLock, write_atomic};
}
