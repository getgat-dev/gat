//! Stateful repository workflows and execution coordination for `gat`.
//!
//! `gat-engine` owns operation snapshots, repository mutations, worktree
//! reconciliation, and stateful cache and remote sessions. It depends on
//! `gat-core` and the opaque physical capabilities exposed by `gat-io`;
//! command orchestration and presentation remain above this crate.
//!
//! Implementation modules are private; callers use the deliberate crate-root
//! operation and view capabilities.
//!
//! The command-facing [`Repository`] exposes neither its physical layout nor
//! a way to open `gat-io` stores on it.
//!
//! ```compile_fail,E0624
//! fn inspect(repository: &gat_engine::Repository) {
//!     let _ = repository.layout();
//! }
//! ```
//!
//! ```compile_fail,E0308
//! fn inspect(repository: &gat_engine::Repository) {
//!     let _: &gat_io::RepositoryLayout = repository;
//! }
//! ```
//!
//! Route identities stay inside the compiled policy; reports borrow the
//! selecting route's name through [`EffectivePathPolicy::route_name`].
//!
//! ```compile_fail,E0624
//! fn inspect(remote: gat_engine::ResolvedRemote) {
//!     let _ = remote.route();
//! }
//! ```
//!
//! Only engine reconciliation can turn an [`Operation`] into a mutation.
//!
//! ```compile_fail,E0624
//! fn bypass(operation: &mut gat_engine::Operation<'_>) {
//!     let _ = operation.mutate(None);
//! }
//! ```

mod cache_session;
mod compare;
mod config_file;
mod desired_operation;
mod desired_revision;
mod desired_view;
mod gc;
mod gitignore;
mod history;
mod initialization;
mod invocation;
mod limits;
mod maintenance;
mod merge_driver;
mod mount;
mod observation;
mod operation;
mod operation_config;
mod path_policy;
mod remote_catalog;
mod remote_executor;
mod remote_open;
mod remote_session;
mod repo_snapshot;
mod repository;
mod repository_access;
mod repository_mutation;
mod resources;
mod session;
mod transfer;
mod workspace;
mod worktree;

pub use gat_io::{
    AddExclusion, AddExclusionReason, CachePresence, InvalidFileRemoteReason, MergeAttributes,
};

pub use compare::{
    ChangedRow, CompareError, CompareErrorKind, CurrentComparison, RowChange, Unchanged,
};
pub use config_file::{
    ConfigFileLoadError, ConfigFileSaveError, load as load_config_file, save as save_config_file,
};
pub use desired_operation::{DesiredOperation, SelectionOperation};
pub use desired_revision::{DesiredRevisionError, StaleDesiredRevisionError};
pub use desired_view::DesiredView;
pub use gc::{
    GcDecision, GcError, GcFailure, GcFailureKind, GcOptions, GcReport, GcRepositoryFailureKind,
    GcRepositoryIssue,
};
pub use gitignore::{GitIgnoreClean, GitIgnoreFailureKind, GitIgnoreInspect, GitIgnoreStatus};
pub use history::{HistoryCoverage, HistoryError, HistoryErrorKind, parse_cli_date};
pub use initialization::{
    GitIntegrationStatus, HookInstallation, InitializationError, InitializationErrorKind,
    InitializationService, ManagedHook, ResolvedCacheLocation,
};
pub use invocation::{EnvironmentName, InputValueReason, Invocation, InvocationInputError};
pub use limits::{
    ExecutionLimits, LOCAL_TRANSFER_CONCURRENCY, RemoteConcurrency, RemoteLimits, SyncLimits,
    TransferLimits,
};
pub use maintenance::{
    CacheClean, CacheDbState, CacheInspect, CachePurge, CacheRepair, CandidateInvalidReason,
    CandidateOutcome, DbIntegrityFailure, DbUnreadableReason, GitRepair, LiveLockInvalidReason,
    LiveLockState, LockClean, LockMaintenanceState, LockRepair, LockRepairRequest,
    MaintenanceError, MaintenanceErrorKind, MaintenanceService, PreparedTxnStatus, RecoveryChoice,
    RecoverySelectionFailure, RepositoryInspection, StateClean, StateDbState, StateInspect,
    StateRepair, TemporaryCleanOutcome, TransactionKind, TransactionState,
};
pub use merge_driver::{MergeDriverError, MergeStage, merge_driver};
pub(crate) use mount::{
    LockedMount, MountChange, MountSourceLocation, MountTransition, PreparedMountSource,
};
pub use mount::{
    MountMutationOutcome, MountService, MountSourceError, MountSourceErrorKind, MountWorkflowError,
};
pub use observation::ObservedOperation;
pub use operation::Operation;
pub use path_policy::{
    EffectivePathPolicy, MountFileOwnership, MountOwnership, PathPolicyError, ResolvedRemote,
    UnknownRemoteOverrideError,
};
pub use remote_catalog::{RemoteCatalog, RemoteCatalogError, RemoteId, RemoteIdentityError};
pub use remote_executor::TransferCancellation;
pub use remote_open::{RemoteOpenError, RemoteOpenFailureKind};
pub use remote_session::RemoteSessionError;
#[cfg(any(test, feature = "test-support"))]
pub use repo_snapshot::acquire_operation_without_desired_state;
pub use repo_snapshot::{
    MountRecoveryFailureKind, RepoSnapshotError, RepoSnapshotErrorKind, SnapshotFailureKind,
};
pub use repository::{
    ConfigAccessFailureKind, ConfigLayers, ConfigLoadCause, ConfigLoadFailure, Confirmed,
    PinnedConfig, Repository, RepositoryError,
};
pub use repository_access::{
    FilesystemFailureKind, LockFailureKind, RepositoryAccessError, RepositoryAccessFailureKind,
    StateFailureKind,
};
pub use repository_mutation::{
    AddPreparation, DesiredMutation, MaterializationSession, MaterializedEntry, PreparedMove,
    Publication, RepositoryMutationError, RepositoryStateError,
};
pub use resources::*;
pub use transfer::{
    CopyRequest, DownloadFailure, DownloadOutcome, Downloader, FileUploadFailure, ObjectDemand,
    PresenceCheck, PublishError, PublishStatus, Publisher, ReceiveError, ReceiveObject,
    ReceiveRemoteFailureKind, RemoteCopy, RemotePresenceError, RepairResult, Routing,
    TransferCacheError, TransferCacheOperation, TransferFiles, TransferRoute,
    UploadCacheFailureKind, UploadError, UploadPhase, UploadRemoteFailureKind,
    UploadWriteFailureKind, repair, visit_history_entries, visit_transfer_entries,
};
pub use workspace::sync::{
    CacheFailureKind as SyncCacheFailureKind, FileStateFailureKind as SyncFileStateFailureKind,
    MutationAuthorityFailureKind as SyncMutationAuthorityFailureKind,
    Obstruction as SyncObstruction, ReconciliationPolicy, SyncError, SyncErrorKind, SyncOptions,
    SyncOutcome, SyncPass, SyncTransfers, WorktreePathFailureKind as SyncWorktreePathFailureKind,
};
pub use worktree::{
    EntryKind, FileRemoval, MoveError as WorktreeMoveError, PendingMove,
    RemoveError as WorktreeRemoveError, RestoreMoveDestinationError,
    RollbackError as WorktreeRollbackError, WorktreePathError, move_path as move_worktree_path,
    reject_infrastructure_path, validate_mutation_path, validate_mutation_paths,
};

/// Initializes the remote backends once during process bootstrap.
///
/// Keeping this at the engine boundary prevents the application shell from
/// depending on the physical remote implementation. Callers should invoke it
/// once before opening any remotes, not per operation.
pub fn initialize_backends() {
    gat_io::initialize_backends();
}

#[cfg(test)]
pub(crate) mod test_harness {
    use std::path::Path;

    pub struct TestRepo(tempfile::TempDir);

    impl TestRepo {
        pub fn path(&self) -> &Path {
            self.0.path()
        }
    }

    pub fn git_repo() -> TestRepo {
        TestRepo(test_support_git::empty_git_repo())
    }

    pub use crate::test_support::{repository, repository_with_home};

    pub fn git(dir: &Path, args: &[&str]) {
        test_support_git::run_git(dir, args);
    }

    pub fn commit_all(dir: &Path, message: &str) {
        git(dir, &["add", "-A"]);
        git(dir, &["commit", "--quiet", "--allow-empty", "-m", message]);
    }

    pub fn test_repo() -> TestRepo {
        let repo = git_repo();
        commit_all(repo.path(), "initial");
        repo
    }

    /// A lock entry whose object ID repeats `byte`.
    pub fn entry(path: &str, byte: u8) -> gat_core::lock::Entry {
        gat_core::lock::Entry {
            path: gat_core::lexical_path::GatPath::parse_canonical(path).unwrap(),
            oid: gat_core::oid::Oid::from_bytes([byte; 32]),
        }
    }

    /// A repository whose lock tracks only `a.bin`.
    pub fn tracked_repo() -> (TestRepo, crate::Repository) {
        let tmp = test_repo();
        let repo = repository(tmp.path());
        repo.publish_lock_fixture(&gat_core::lock::Lock {
            entries: vec![entry("a.bin", 1)],
        })
        .unwrap();
        (tmp, repo)
    }

    /// Observes content access to one lock shard from creation until drop,
    /// independent of filesystem permissions or the running user.
    pub struct LockShardContentAccess {
        _hook: gat_io::lock_race_test_hooks::HookGuard,
        observed_reads: std::sync::Arc<std::sync::atomic::AtomicUsize>,
    }

    impl LockShardContentAccess {
        /// Content reads of the observed path since creation, on any
        /// thread. Every lock-file content read runs the path's hook first,
        /// and the shard is parsed only from text one of them read, so
        /// parses on worker threads are covered too.
        pub fn count(&self) -> usize {
            self.observed_reads
                .load(std::sync::atomic::Ordering::SeqCst)
        }
    }

    /// Starts observing content access to the lock shard at `path`.
    pub fn observe_lock_shard_content_access(path: &Path) -> LockShardContentAccess {
        let observed_reads = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let counter = std::sync::Arc::clone(&observed_reads);
        LockShardContentAccess {
            _hook: gat_io::lock_race_test_hooks::install(path.to_path_buf(), move |_| {
                counter.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            }),
            observed_reads,
        }
    }
}

#[cfg(any(test, feature = "test-support"))]
pub mod test_support {
    /// Opens the repository at `root` through an invocation built from
    /// explicit empty inputs, never from the ambient process environment.
    ///
    /// # Panics
    /// Never in practice: empty invocation inputs are always valid.
    #[must_use]
    pub fn repository(root: &std::path::Path) -> crate::Repository {
        crate::Invocation::from_pairs([] as [(&str, &str); 0])
            .expect("empty invocation inputs are valid")
            .repository_at(root.to_path_buf())
    }

    /// Opens the repository at `root` with `home` as its only invocation
    /// input, so global configuration resolves inside the fixture.
    ///
    /// # Panics
    /// Never in practice: a home is always a valid invocation input.
    #[must_use]
    pub fn repository_with_home(
        root: &std::path::Path,
        home: &std::path::Path,
    ) -> crate::Repository {
        crate::Invocation::from_pairs([(
            if cfg!(windows) { "USERPROFILE" } else { "HOME" },
            home.as_os_str(),
        )])
        .expect("a home invocation input is valid")
        .repository_at(root.to_path_buf())
    }

    #[must_use]
    pub fn sync_flush_failure(
        primary: crate::SyncError,
        flush: crate::SyncError,
    ) -> crate::SyncError {
        crate::SyncError::flush_after_failure(primary, flush)
    }

    pub use crate::gc::test_support::{gc_sweep_failure, repository_issue};
    pub use crate::gitignore::reconcile as reconcile_gitignore_for_test;
    pub use crate::limits::ExecutionLimits;
    pub use crate::path_policy::test_support::{
        policy_comparisons, policy_compilations, remote_route_resolutions,
    };
    pub use crate::remote_session::test_support::{remote_open_count_for, remote_opens};
    pub use crate::repository_mutation::{
        load_materialized_for_test, record_materialized_for_test,
    };
    pub use crate::transfer::test_support::{
        reset_transfer_in_flight_high_water, transfer_admissions, transfer_in_flight_high_water,
    };
    pub use crate::workspace::sync::execute::test_support::do_rematerialize_calls;
    pub use crate::workspace::sync::plan::test_support::merge_buffer_high_water;
    pub use crate::workspace::sync::sync_from_snapshot;

    /// Bring the desired half of `store` up to date with the live lock.
    ///
    /// # Errors
    ///
    /// As [`gat_io::StateStore::refresh_desired_state`].
    pub fn refresh_desired_index(
        repo: &crate::Repository,
        store: &mut gat_io::StateStore,
    ) -> Result<gat_io::DesiredRefresh, gat_io::DesiredRefreshError> {
        store.refresh_desired_state(repo.layout())
    }

    pub const LARGE_FILE_INGEST_THRESHOLD: u64 =
        crate::repository_mutation::LARGE_FILE_INGEST_THRESHOLD;

    #[must_use]
    pub fn remote_url_validation_error_for_test(
        template: &str,
        message: &'static str,
    ) -> crate::RemoteOpenError {
        crate::RemoteOpenError::from_io(
            &template.into(),
            gat_io::remote_test_support::backend_open_error(message),
        )
    }

    use gat_core::config::RemotesConfig;
    use gat_core::name::RemoteName;
    use std::cell::Cell;
    use std::collections::BTreeMap;

    thread_local! {
        static CACHE_LOCATION_RESOLUTIONS: Cell<usize> = const { Cell::new(0) };
        static CONFIG_LOADS: Cell<usize> = const { Cell::new(0) };
        static CANONICAL_OBSERVATIONS: Cell<usize> = const { Cell::new(0) };
    }

    /// Opens a configured remote through the authoritative operation-scoped
    /// engine service and returns its semantic engine error.
    ///
    /// # Panics
    /// Panics if the test catalog cannot be built or the remote unexpectedly opens successfully.
    #[must_use]
    pub fn remote_session_error_for_test(
        template: &str,
    ) -> crate::remote_session::RemoteSessionError {
        let name = RemoteName::from_string("origin".to_string());
        let remotes = RemotesConfig {
            by_name: BTreeMap::from([(
                name.clone(),
                gat_core::endpoint::RemoteUrlTemplate::from_string(template.to_string()).into(),
            )]),
            default: Some(name.clone()),
        };
        let catalog = crate::remote_catalog::RemoteCatalog::from_config(&remotes)
            .expect("the test remote catalog is valid");
        let id = catalog
            .id_of(&name)
            .expect("the test remote is present in the catalog");
        crate::remote_session::RemoteSession::new()
            .open(
                &catalog,
                id,
                &gat_core::progress::ProgressHandle::default(),
                &gat_core::progress::ProgressActivity::Working,
            )
            .expect_err("the test remote must fail to open")
            .expect_failure()
    }

    #[must_use]
    pub fn cache_db_opens() -> usize {
        gat_io::cache_proof_test_support::snapshot().cache_db_opens
    }

    /// Deletes the repository's state database and its sidecars, simulating
    /// a lost database that `repair_state` must rebuild.
    ///
    /// # Panics
    /// Panics when the database files cannot be removed.
    pub fn reset_state_database(repo: &crate::Repository) {
        gat_io::state_reset_database_for_test(repo.layout()).unwrap();
    }

    /// Resolves the repository's operational cache as an opaque capability.
    ///
    /// Cross-layer tests use this instead of turning the presentation-only
    /// cache location back into an operational path.
    ///
    /// # Panics
    /// Panics when the fixture configuration cannot be loaded.
    #[must_use]
    pub fn cache_root(repo: &crate::Repository) -> gat_io::CacheRoot {
        repo.resolved_cache_root().unwrap()
    }

    pub fn record_cache_location_resolution() {
        CACHE_LOCATION_RESOLUTIONS.with(|count| count.set(count.get() + 1));
    }

    pub fn cache_location_resolutions() -> usize {
        CACHE_LOCATION_RESOLUTIONS.with(Cell::get)
    }

    pub fn record_config_load() {
        CONFIG_LOADS.with(|count| count.set(count.get() + 1));
    }

    pub fn config_loads() -> usize {
        CONFIG_LOADS.with(Cell::get)
    }

    pub fn record_canonical_observation() {
        CANONICAL_OBSERVATIONS.with(|count| count.set(count.get() + 1));
    }

    pub fn canonical_observations() -> usize {
        CANONICAL_OBSERVATIONS.with(Cell::get)
    }

    pub fn reset_canonical_observations() {
        CANONICAL_OBSERVATIONS.with(|count| count.set(0));
    }
}
