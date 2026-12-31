//! The coherent command-snapshot barrier: the
//! synchronization boundary a non-mount command crosses to obtain one
//! coherent repository generation of effective config, and -- for callers
//! that need it -- desired state, before doing any planning/execution work.
//!
//! This module owns only the *generic* barrier: acquire the repo lock,
//! recover any pending mount transaction, load effective config, and
//! (optionally) refresh/pin the desired-state mirror, all inside one lock
//! acquisition. Mount-specific durable journal mechanics stay in `gat-io`;
//! the engine-owned recovery workflow runs directly inside this barrier.

use crate::repository::{Repository as Repo, RepositoryError};
use gat_core::name::{RemoteName, RouteName, SelectionName};
use gat_core::progress::{
    ProgressActivity, ProgressOperation, ProgressReporter, ProgressSpec, ProgressUnit,
    with_progress,
};
use gat_io::{AtomicError, RepoLock};
use gat_io::{DesiredStateOpenError, PinnedDesired, StateStoreError};

use crate::mount::MountWorkflowError;
use crate::operation_config::OperationConfig;
use crate::repository_access::{
    AtomicFailureKind, RepositoryAccessFailureKind, classify_atomic as classify_repository_atomic,
    classify_io,
};
use crate::workspace::sync::{PreviewState, SyncError, SyncOptions, SyncOutcome};

use crate::repository_access::classify_state;
use crate::repository_access::{FilesystemFailureKind, LockFailureKind, StateFailureKind};

/// Semantic mount-recovery stage at which acquisition failed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MountRecoveryFailureKind {
    Conflict,
    InterruptedTransaction,
    RepositoryState,
    Persistence,
}

/// Safe context for configuration failures during snapshot acquisition.
/// Keep the technical source private, including endpoints and route paths.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SnapshotFailureKind {
    UnknownSelection(SelectionName),
    UnknownDefaultRemote(RemoteName),
    UnknownRouteRemote {
        route: RouteName,
        remote: RemoteName,
    },
    ConflictingRoutes {
        first: RouteName,
        second: RouteName,
    },
    /// Only mount names and repository-relative targets, never upstream URLs.
    OverlappingMounts {
        name: Option<String>,
        target: String,
        other_name: String,
        other_target: String,
    },
    RemoteConfiguration,
    PathPolicy,
}

/// Application-facing category for a coherent repository-snapshot failure.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum RepoSnapshotErrorKind {
    Cancelled,
    Repository,
    RepositoryLocked,
    RepositoryLock(FilesystemFailureKind),
    MountRecovery(MountRecoveryFailureKind),
    MountPending,
    Configuration(
        Option<gat_core::config::ConfigScope>,
        crate::ConfigAccessFailureKind,
    ),
    State(StateFailureKind),
    Lock(LockFailureKind),
    Snapshot(SnapshotFailureKind),
    Filesystem(FilesystemFailureKind),
    Cache,
    InvalidPath,
    Conflict,
}

type BoxedSource = Box<dyn std::error::Error + Send + Sync + 'static>;

/// Failure to acquire one coherent command snapshot.
///
/// Physical lock, state, cache, worktree, and repository errors remain
/// available through the technical source chain without exposing their
/// implementation variants or paths above the engine boundary.
#[derive(Debug)]
pub struct RepoSnapshotError {
    kind: RepoSnapshotErrorKind,
    source: BoxedSource,
}

impl RepoSnapshotError {
    fn new(
        kind: RepoSnapshotErrorKind,
        source: impl std::error::Error + Send + Sync + 'static,
    ) -> Self {
        Self {
            kind,
            source: Box::new(source),
        }
    }

    #[must_use]
    pub const fn kind(&self) -> &RepoSnapshotErrorKind {
        &self.kind
    }
}

impl std::fmt::Display for RepoSnapshotError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let stage = match self.kind {
            RepoSnapshotErrorKind::Cancelled => "continue a cancelled operation",
            RepoSnapshotErrorKind::Repository => "open the repository",
            RepoSnapshotErrorKind::RepositoryLocked | RepoSnapshotErrorKind::RepositoryLock(_) => {
                "acquire repository state"
            }
            RepoSnapshotErrorKind::MountRecovery(_) => "recover an interrupted mount mutation",
            RepoSnapshotErrorKind::MountPending => {
                "read a repository with an unfinished mount change"
            }
            RepoSnapshotErrorKind::Configuration(_, _) => "load repository configuration",
            RepoSnapshotErrorKind::State(_) => "open repository state",
            RepoSnapshotErrorKind::Lock(_) => "read gat.lock",
            RepoSnapshotErrorKind::Snapshot(_) => "compile repository configuration",
            RepoSnapshotErrorKind::Filesystem(_) => "access repository files",
            RepoSnapshotErrorKind::Cache => "access the local object cache",
            RepoSnapshotErrorKind::InvalidPath => "validate a repository path",
            RepoSnapshotErrorKind::Conflict => "capture a stable desired state",
        };
        write!(formatter, "could not {stage}")
    }
}

impl std::error::Error for RepoSnapshotError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        Some(&*self.source)
    }
}

fn classify_atomic(source: &AtomicError) -> RepoSnapshotErrorKind {
    match classify_repository_atomic(source) {
        AtomicFailureKind::RepositoryLocked => RepoSnapshotErrorKind::RepositoryLocked,
        AtomicFailureKind::Filesystem(kind) => RepoSnapshotErrorKind::Filesystem(kind),
    }
}

const fn classify_repository_access(kind: RepositoryAccessFailureKind) -> RepoSnapshotErrorKind {
    match kind {
        RepositoryAccessFailureKind::Lock(kind) => RepoSnapshotErrorKind::Lock(kind),
        RepositoryAccessFailureKind::Filesystem(kind) => RepoSnapshotErrorKind::Filesystem(kind),
        RepositoryAccessFailureKind::RepositoryLocked => RepoSnapshotErrorKind::RepositoryLocked,
    }
}

fn classify_repository(source: &RepositoryError) -> RepoSnapshotErrorKind {
    match source {
        RepositoryError::Cancelled => RepoSnapshotErrorKind::Cancelled,
        RepositoryError::SettingLock { source } => classify_atomic(source),
        RepositoryError::PendingMountRecovery(source) => {
            RepoSnapshotErrorKind::MountRecovery(source.recovery_failure_kind())
        }
        RepositoryError::PendingMount => RepoSnapshotErrorKind::MountPending,
        RepositoryError::CurrentDirectory(source) => {
            RepoSnapshotErrorKind::Filesystem(classify_io(source))
        }
        RepositoryError::NotRepository => RepoSnapshotErrorKind::Repository,
        RepositoryError::InvalidEffectiveSelections(
            gat_core::config::ConfigError::UnknownSelection { name },
        ) => RepoSnapshotErrorKind::Snapshot(SnapshotFailureKind::UnknownSelection(name.clone())),
        RepositoryError::InvalidEffectiveRoutes(gat_core::config::ConfigError::RouteConflict {
            first_name,
            second_name,
            ..
        }) => RepoSnapshotErrorKind::Snapshot(SnapshotFailureKind::ConflictingRoutes {
            first: first_name.as_str().into(),
            second: second_name.as_str().into(),
        }),
        RepositoryError::InvalidEffectiveMounts(
            gat_core::config::ConfigError::MountTargetOverlap {
                name,
                target,
                other_name,
                other_target,
            },
        ) => RepoSnapshotErrorKind::Snapshot(SnapshotFailureKind::OverlappingMounts {
            name: name.clone(),
            target: target.clone(),
            other_name: other_name.clone(),
            other_target: other_target.clone(),
        }),
        _ => RepoSnapshotErrorKind::Configuration(
            source.config_scope(),
            source.config_failure_kind(),
        ),
    }
}

impl MountWorkflowError {
    /// Classifies the failed workflow stage independently of test instrumentation.
    #[must_use]
    pub const fn recovery_failure_kind(&self) -> MountRecoveryFailureKind {
        match self {
            Self::RecoveryConflict | Self::Path(_) => MountRecoveryFailureKind::Conflict,
            Self::ReadJournal { .. } => MountRecoveryFailureKind::InterruptedTransaction,
            Self::StageRows { .. } | Self::WriteJournal { .. } | Self::Cleanup { .. } => {
                MountRecoveryFailureKind::Persistence
            }
            Self::Acquire { .. }
            | Self::OpenState { .. }
            | Self::ReadState { .. }
            | Self::DeleteRows { .. }
            | Self::PublishConfig { .. }
            | Self::ReplayRows { .. }
            | Self::ReconcileGitIgnore { .. } => MountRecoveryFailureKind::RepositoryState,
            #[cfg(any(test, feature = "test-support"))]
            Self::Fault(_) => MountRecoveryFailureKind::RepositoryState,
        }
    }
}

fn classify_sync(source: &SyncError) -> RepoSnapshotErrorKind {
    use crate::gitignore::GitIgnoreFailureKind;
    use crate::workspace::sync::{
        CacheFailureKind, FileStateFailureKind, MutationAuthorityFailureKind, SyncErrorKind,
        WorktreePathFailureKind,
    };

    match source.kind() {
        SyncErrorKind::Filesystem(kind) | SyncErrorKind::WorktreeMutation { kind, .. } => {
            RepoSnapshotErrorKind::Filesystem(*kind)
        }
        SyncErrorKind::Lock(kind) => RepoSnapshotErrorKind::Lock(*kind),
        SyncErrorKind::State(kind) => RepoSnapshotErrorKind::State(*kind),
        SyncErrorKind::Cache(kind) => match kind {
            CacheFailureKind::PermissionDenied => {
                RepoSnapshotErrorKind::Filesystem(FilesystemFailureKind::PermissionDenied)
            }
            CacheFailureKind::StorageExhausted => {
                RepoSnapshotErrorKind::Filesystem(FilesystemFailureKind::StorageExhausted)
            }
            _ => RepoSnapshotErrorKind::Cache,
        },
        SyncErrorKind::WorktreePath { kind, .. } => match kind {
            WorktreePathFailureKind::Filesystem(kind) => RepoSnapshotErrorKind::Filesystem(*kind),
            _ => RepoSnapshotErrorKind::InvalidPath,
        },
        SyncErrorKind::FileState(kind) => match kind {
            FileStateFailureKind::UnsupportedFileType => RepoSnapshotErrorKind::InvalidPath,
            FileStateFailureKind::Conflict => RepoSnapshotErrorKind::Conflict,
        },
        SyncErrorKind::GitIgnore(kind) => match kind {
            GitIgnoreFailureKind::Lock(kind) => RepoSnapshotErrorKind::Lock(*kind),
            GitIgnoreFailureKind::Configuration(scope, kind) => {
                RepoSnapshotErrorKind::Configuration(*scope, kind.clone())
            }
            GitIgnoreFailureKind::State(kind) => RepoSnapshotErrorKind::State(*kind),
            GitIgnoreFailureKind::Filesystem(kind) => RepoSnapshotErrorKind::Filesystem(*kind),
            GitIgnoreFailureKind::UnsupportedFileType => RepoSnapshotErrorKind::InvalidPath,
            GitIgnoreFailureKind::Conflict => RepoSnapshotErrorKind::Conflict,
        },
        SyncErrorKind::MutationAuthority(kind) => match kind {
            MutationAuthorityFailureKind::Cancelled => RepoSnapshotErrorKind::Cancelled,
            MutationAuthorityFailureKind::Lock(kind) => RepoSnapshotErrorKind::Lock(*kind),
            MutationAuthorityFailureKind::RepositoryLocked => {
                RepoSnapshotErrorKind::RepositoryLocked
            }
            MutationAuthorityFailureKind::Filesystem(kind) => {
                RepoSnapshotErrorKind::Filesystem(*kind)
            }
            MutationAuthorityFailureKind::Configuration(scope, kind) => {
                RepoSnapshotErrorKind::Configuration(*scope, kind.clone())
            }
            MutationAuthorityFailureKind::Conflict => RepoSnapshotErrorKind::Conflict,
        },
    }
}

const fn classify_desired_revision(
    source: &crate::desired_revision::DesiredRevisionError,
) -> RepoSnapshotErrorKind {
    use crate::desired_revision::DesiredRevisionError;

    match source {
        DesiredRevisionError::Access(source) => classify_repository_access(source.kind()),
        DesiredRevisionError::Stale(_) => RepoSnapshotErrorKind::Conflict,
    }
}

impl From<AtomicError> for RepoSnapshotError {
    fn from(source: AtomicError) -> Self {
        let kind = match classify_atomic(&source) {
            RepoSnapshotErrorKind::Filesystem(kind) => RepoSnapshotErrorKind::RepositoryLock(kind),
            kind => kind,
        };
        Self::new(kind, source)
    }
}

impl From<StateStoreError> for RepoSnapshotError {
    fn from(source: StateStoreError) -> Self {
        Self::new(
            RepoSnapshotErrorKind::State(classify_state(&source)),
            source,
        )
    }
}

impl From<crate::operation_config::OperationConfigError> for RepoSnapshotError {
    fn from(source: crate::operation_config::OperationConfigError) -> Self {
        use crate::operation_config::OperationConfigError;
        let kind = match &source {
            OperationConfigError::RemoteCatalog(crate::RemoteCatalogError::UnknownDefault {
                name,
            }) => SnapshotFailureKind::UnknownDefaultRemote(name.as_str().into()),
            OperationConfigError::PathPolicy(crate::PathPolicyError::UnknownRouteRemote {
                route_name,
                remote,
                ..
            }) => SnapshotFailureKind::UnknownRouteRemote {
                route: route_name.as_str().into(),
                remote: remote.as_str().into(),
            },
            OperationConfigError::RemoteCatalog(_) => SnapshotFailureKind::RemoteConfiguration,
            OperationConfigError::PathPolicy(_) => SnapshotFailureKind::PathPolicy,
        };
        Self::new(RepoSnapshotErrorKind::Snapshot(kind), source)
    }
}

impl From<crate::desired_revision::DesiredRevisionError> for RepoSnapshotError {
    fn from(source: crate::desired_revision::DesiredRevisionError) -> Self {
        let kind = classify_desired_revision(&source);
        Self::new(kind, source)
    }
}

impl From<MountWorkflowError> for RepoSnapshotError {
    fn from(source: MountWorkflowError) -> Self {
        let kind = RepoSnapshotErrorKind::MountRecovery(source.recovery_failure_kind());
        Self::new(kind, source)
    }
}

impl From<RepositoryError> for RepoSnapshotError {
    fn from(source: RepositoryError) -> Self {
        let kind = classify_repository(&source);
        Self::new(kind, source)
    }
}

impl From<SyncError> for RepoSnapshotError {
    fn from(source: SyncError) -> Self {
        let kind = classify_sync(&source);
        Self::new(kind, source)
    }
}

type Result<T> = std::result::Result<T, RepoSnapshotError>;

/// Report the potentially blocking acquisition separately from recovery,
/// which may open its own progress tasks once authority is held.
pub(crate) fn waiting_for_repository<L>(
    progress: &dyn ProgressReporter,
    acquire: impl FnOnce() -> std::result::Result<L, AtomicError>,
) -> std::result::Result<L, AtomicError> {
    with_progress(
        progress,
        ProgressSpec::indeterminate(ProgressOperation::WaitingForRepository),
        |_| acquire(),
    )
}

/// Acquire the repository lock with no mount mutation left to complete.
pub(crate) fn lock_after_recovery(
    repo: &Repo,
    progress: &dyn ProgressReporter,
) -> Result<RepoLock> {
    loop {
        let guard = waiting_for_repository(progress, || repo.acquire_repository_lock())?;
        if !repo.mounts().is_pending() {
            repo.check_cancelled()?;
            return Ok(guard);
        }
        // Recovery publishes configuration, whose lock comes first in the
        // lock order. The mount may be complete once both are held.
        drop(guard);
        let lock = waiting_for_repository(progress, || repo.acquire_configuration_lock())?;
        crate::mount::recover_pending_locked(repo, lock, progress)?;
        repo.check_cancelled()?;
    }
}

fn lock_and_load_config(
    repo: &Repo,
    progress: &dyn ProgressReporter,
) -> Result<(RepoLock, gat_core::config::Config)> {
    let guard = lock_after_recovery(repo, progress)?;
    let config = repo.load_config()?;
    Ok((guard, config))
}

/// The barrier a command crosses to obtain one coherent generation of
/// effective configuration *and* desired state. Mount recovery, the
/// configuration read and the refresh of the desired mirror share a single
/// [`gat_io::RepoLock`] acquisition. Done separately, a mount command could
/// complete between them and pair old configuration with new desired rows.
///
/// All three steps are local and cheap when nothing changed. The lock is
/// never held around network work.
pub(crate) fn recover_and_pin_state(
    repo: &Repo,
    progress: &dyn ProgressReporter,
) -> Result<(gat_core::config::Config, PinnedDesired)> {
    let (_guard, config) = lock_and_load_config(repo, progress)?;
    let pinned = with_progress(
        progress,
        ProgressSpec::indeterminate(ProgressOperation::LoadingState),
        |_| PinnedDesired::open(repo.layout()),
    )
    .map_err(|error| match error {
        DesiredStateOpenError::Open(error) => RepoSnapshotError::from(error),
        DesiredStateOpenError::Refresh(error) => SyncError::from(error).into(),
    })?;
    Ok((config, pinned))
}

impl Repo {
    /// Preview a sync without taking a lock or writing anything. The
    /// configuration, validated lock and optional materialized ledger are
    /// observed together. The caller's selection scope travels back with the
    /// preview.
    pub fn preview_sync<T, E>(
        &self,
        progress: &dyn ProgressReporter,
        resolve: impl FnOnce(&gat_core::config::Config) -> std::result::Result<(SyncOptions, T), E>,
    ) -> std::result::Result<(SyncOutcome, T), E>
    where
        E: From<RepoSnapshotError> + From<RepositoryError> + From<SyncError>,
    {
        let loading = progress.begin(ProgressSpec::indeterminate(ProgressOperation::LoadingState));
        let (config, state) = crate::observation::observe(self, |_| {
            PreviewState::open(self, Some(&loading.handle())).map_err(RepoSnapshotError::from)
        })?;
        loading.finish();

        OperationConfig::compile_policy(&config).map_err(RepoSnapshotError::from)?;
        let (options, scope) = resolve(&config)?;
        let task = progress.begin(ProgressSpec::items(
            ProgressOperation::Synchronizing,
            ProgressUnit::Files,
            None,
        ));
        self.check_cancelled()?;
        let cache_root = self.resolved_cache_root_from(&config);
        let outcome = state.plan(
            &config,
            &cache_root,
            &crate::limits::ExecutionLimits::from_network(config.network.resolve()),
            &options,
            Some(&task.handle()),
        )?;
        task.set_activity(ProgressActivity::Working);
        self.check_cancelled()?;
        Ok((outcome, scope))
    }

    /// Capture add's config and pinned desired state under the coherent recovery
    /// barrier, then release repository synchronization before local preparation.
    /// The callback keeps the captured config alive through mutation publication.
    /// With `force`, discovery skips loading and applying `.gatignore`.
    ///
    /// # Errors
    ///
    /// Returns snapshot, state preparation, or callback errors.
    pub fn with_add_state<T, E>(
        &self,
        force: bool,
        progress: &dyn ProgressReporter,
        run: impl FnOnce(
            &gat_core::config::Config,
            crate::AddPreparation<'_, '_>,
        ) -> std::result::Result<T, E>,
    ) -> std::result::Result<T, E>
    where
        E: From<RepoSnapshotError> + From<crate::RepositoryStateError>,
    {
        let guard = lock_after_recovery(self, progress)?;
        let config = self
            .load_config_layers()
            .and_then(crate::ConfigLayers::into_pinned)
            .map_err(RepoSnapshotError::from)?;
        let loading = progress.begin(ProgressSpec::indeterminate(ProgressOperation::LoadingState));
        loading.set_activity(ProgressActivity::RefreshingDesiredState);
        let desired = crate::AddPreparation::open(self, &config, force)?;
        drop(guard);
        loading.finish();
        run(&config.effective, desired)
    }

    /// Capture config and mutation state coherently, retaining repository
    /// authority through selection, worktree changes, and publication. Every
    /// change needs the callback to [`confirm`](crate::PinnedConfig::confirm)
    /// the configuration first.
    pub fn with_desired_mutation<T, E>(
        &self,
        progress: &dyn ProgressReporter,
        run: impl FnOnce(
            &crate::PinnedConfig,
            crate::DesiredMutation<'_, '_>,
        ) -> std::result::Result<T, E>,
    ) -> std::result::Result<T, E>
    where
        E: From<RepoSnapshotError> + From<crate::RepositoryMutationError>,
    {
        // The nested mutation guard is reentrant; this outer guard owns the
        // OS lock and must remain alive until the callback returns.
        let _guard = lock_after_recovery(self, progress)?;
        let config = self
            .load_config_layers()
            .and_then(crate::ConfigLayers::into_pinned)
            .map_err(RepoSnapshotError::from)?;
        let desired = with_progress(
            progress,
            ProgressSpec::indeterminate(ProgressOperation::LoadingState),
            |_| crate::DesiredMutation::acquire(self, config.config()),
        )?;
        run(&config, desired)
    }
}

/// Build a test operation without refreshing the desired mirror.
#[cfg(any(test, feature = "test-support"))]
pub fn acquire_operation_without_desired_state<'repo>(
    repo: &'repo Repo,
    progress: &dyn ProgressReporter,
) -> Result<crate::operation::Operation<'repo>> {
    let (_guard, config) = lock_and_load_config(repo, progress)?;
    // A cold revision read can hash every shard, so it gets its own progress
    // task; recovery has already finished any task it opened.
    let loading = progress.begin(ProgressSpec::indeterminate(ProgressOperation::LoadingState));
    loading.set_activity(ProgressActivity::RefreshingDesiredState);
    let desired = repo.current_desired_identity()?;
    loading.finish();
    let config = OperationConfig::compile(repo, config)?;
    let session = crate::session::Session::new(repo, config.config());
    Ok(crate::operation::Operation::new(
        repo, config, desired, session,
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use gat_core::lexical_path::GatPath;
    use std::error::Error as _;
    use std::path::PathBuf;

    fn tracked_repo() -> (crate::test_harness::TestRepo, Repo) {
        let tmp = crate::test_harness::test_repo();
        let repo = crate::test_harness::repository(tmp.path());
        std::fs::write(tmp.path().join("a.bin"), b"payload").unwrap();
        let mut lock = gat_io::LockStore::load_repository(repo.layout()).unwrap();
        let (ingested, _) = repo
            .resolved_cache_root()
            .unwrap()
            .writer()
            .ingest(&b"payload"[..])
            .unwrap();
        lock.upsert(GatPath::parse_canonical("a.bin").unwrap(), ingested.oid);
        repo.publish_lock_fixture(&lock).unwrap();
        (tmp, repo)
    }

    #[test]
    fn pinned_refresh_keeps_the_comparison_on_one_desired_generation() {
        let (_tmp, repo) = tracked_repo();
        let (_, pinned) = recover_and_pin_state(&repo, &gat_core::progress::NoopProgress).unwrap();
        assert_eq!(
            pinned.refresh().shard_levels(),
            gat_core::lock::LockShardLevels::FLAT
        );

        let mut writer = gat_io::StateStore::open(repo.layout()).unwrap();
        writer
            .upsert_desired_for_test(
                &[gat_core::lock::Entry {
                    path: GatPath::parse_canonical("later.bin").unwrap(),
                    oid: gat_core::oid::Oid::from_hex(&"a".repeat(64)).unwrap(),
                }],
                gat_core::lock::LockShardLevels::FLAT,
            )
            .unwrap();

        let lock = pinned.store().load_desired_as_lock().unwrap();
        assert_eq!(lock.entries.len(), 1);
        assert_eq!(lock.entries[0].path, "a.bin");
    }

    /// The operation must compare against exactly the generation whose rows it
    /// reads, not a second observation that could already differ.
    #[test]
    fn an_operation_captures_the_generation_of_its_own_refresh() {
        let (_tmp, repo) = tracked_repo();
        crate::test_support::reset_canonical_observations();

        let operation =
            crate::DesiredOperation::acquire(&repo, &gat_core::progress::NoopProgress).unwrap();

        assert_eq!(crate::test_support::canonical_observations(), 0);
        let store = gat_io::StateStore::open(repo.layout()).unwrap();
        assert_eq!(
            operation.operation().desired_identity(),
            store.desired_identity().unwrap()
        );
    }

    #[derive(Debug, thiserror::Error)]
    enum MutationTestError {
        #[error(transparent)]
        Snapshot(#[from] RepoSnapshotError),
        #[error(transparent)]
        Mutation(#[from] crate::RepositoryMutationError),
    }

    #[test]
    fn coherent_mutation_keeps_the_os_lock_through_the_callback() {
        let (tmp, repo) = tracked_repo();
        let probe = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .open(tmp.path().join(".gat/state/sync.lock"))
            .unwrap();
        repo.with_desired_mutation(
            &gat_core::progress::NoopProgress,
            |_, desired| -> std::result::Result<(), MutationTestError> {
                assert!(matches!(
                    probe.try_lock(),
                    Err(std::fs::TryLockError::WouldBlock)
                ));
                assert!(desired.desired_any_subtree(&GatPath::parse_canonical("a.bin").unwrap())?);
                Ok(())
            },
        )
        .unwrap();
        probe.try_lock().unwrap();
    }

    #[test]
    fn repository_lock_timeout_is_semantic_and_retains_its_physical_source() {
        let marker = PathBuf::from("/private/repository/.gat/state/sync.lock");
        let err = RepoSnapshotError::from(AtomicError::LockTimedOut {
            path: marker.clone(),
        });

        assert_eq!(*err.kind(), RepoSnapshotErrorKind::RepositoryLocked);
        assert!(!err.to_string().contains(marker.to_string_lossy().as_ref()));
        assert!(
            err.source()
                .and_then(|source| source.downcast_ref::<AtomicError>())
                .is_some_and(|source| matches!(
                    source,
                    AtomicError::LockTimedOut { path } if path == &marker
                ))
        );
    }

    #[test]
    fn corrupt_state_is_classified_without_exposing_storage_details() {
        let marker = "private-state-row-marker";
        let err = RepoSnapshotError::from(StateStoreError::InvalidRow {
            detail: marker.to_string(),
        });

        assert_eq!(
            *err.kind(),
            RepoSnapshotErrorKind::State(StateFailureKind::Corrupt)
        );
        assert!(!err.to_string().contains(marker));
        assert!(
            err.source()
                .and_then(|source| source.downcast_ref::<StateStoreError>())
                .is_some_and(|source| matches!(source, StateStoreError::InvalidRow { detail } if detail == marker))
        );
    }

    #[test]
    fn invalid_snapshot_configuration_retains_the_typed_snapshot_error() {
        let err = RepoSnapshotError::from(
            crate::operation_config::OperationConfigError::RemoteCatalog(
                crate::remote_catalog::RemoteCatalogError::UnknownDefault {
                    name: "missing".to_string(),
                },
            ),
        );

        assert_eq!(
            *err.kind(),
            RepoSnapshotErrorKind::Snapshot(SnapshotFailureKind::UnknownDefaultRemote(
                "missing".into()
            ))
        );
        assert!(
            err.source()
                .and_then(
                    |source| source.downcast_ref::<crate::operation_config::OperationConfigError>()
                )
                .is_some()
        );
    }
}
