//! Repository-bound mount recovery and state-transition workflows.
//!
//! Commands retain CLI conversion, scope/ownership/route policy, outcome
//! construction, and presentation. This module owns the repository mutation
//! lock and the complete journal -> delete -> config -> replay protocol, which
//! mutations and recovery share.
//! Journal codecs and staged files remain in `gat-io`; physical desired-state
//! shape and `SQLite` coordination remain behind its opaque mount session.

use crate::LockFailureKind;
use crate::repository::{ConfigLayers, Repository, RepositoryError};
use crate::resources::defining_scope;
use gat_core::config::{Config, ConfigScope, MountConfig};
use gat_core::git::{GitCommitId, GitRevisionSpec};
use gat_core::git_location::GitLocationSpec;
use gat_core::lexical_path::{GatPath, GatSubpath};
use gat_core::name::MountName;
use gat_core::progress::{
    ProgressActivity, ProgressHandle, ProgressOperation, ProgressReporter, ProgressSpec,
    ProgressUnit, with_progress,
};
use gat_core::selection::Selection;
use gat_io::{AtomicError, ConfigurationLock};
use gat_io::{DesiredPublicationError, MountMutationSession, MountReplayResult, StateStoreError};
use gat_io::{MountJournal, MountJournalError, MountTxnChange, MountTxnPhase, MountTxnRecord};

type BoxedSource = Box<dyn std::error::Error + Send + Sync + 'static>;

const MOUNT_IMPORT_WINDOW: std::num::NonZeroUsize = std::num::NonZeroUsize::new(4096).unwrap();

/// A parsed mount source location whose physical Git representation remains
/// below the command boundary.
pub(crate) struct MountSourceLocation {
    location: gat_io::GitLocation,
}

#[derive(Clone, Copy)]
pub(crate) enum MountSourceOrigin {
    Argument,
    Saved,
}

#[derive(Debug, thiserror::Error)]
#[error("could not prepare the mount source repository")]
pub struct MountSourceError {
    kind: MountSourceErrorKind,
    #[source]
    source: BoxedSource,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MountSourceErrorKind {
    Cancelled,
    InvalidLocation,
    MissingRepositoryName,
    LocalSourceMissing,
    ResolvePath,
    CreateTemporary,
    ClonePrepare,
    CloneFetch,
    OpenRepository,
    ResolveRevision,
    UnsupportedHashKind,
    LoadConfig,
    LoadLock(LockFailureKind),
    InferredTarget,
}

impl MountSourceError {
    #[must_use]
    pub const fn kind(&self) -> MountSourceErrorKind {
        self.kind
    }

    fn new(
        kind: MountSourceErrorKind,
        source: impl std::error::Error + Send + Sync + 'static,
    ) -> Self {
        Self {
            kind,
            source: Box::new(source),
        }
    }

    fn location(source: gat_io::GitLocationError) -> Self {
        let kind = match source {
            gat_io::GitLocationError::Invalid => MountSourceErrorKind::InvalidLocation,
            gat_io::GitLocationError::NoRepositoryName => {
                MountSourceErrorKind::MissingRepositoryName
            }
        };
        Self::new(kind, source)
    }

    fn prepare(source: gat_io::PrepareGitRepositoryError) -> Self {
        let kind = match &source {
            gat_io::PrepareGitRepositoryError::LocalSourceMissing { .. } => {
                MountSourceErrorKind::LocalSourceMissing
            }
            gat_io::PrepareGitRepositoryError::ResolveLocal { .. } => {
                MountSourceErrorKind::ResolvePath
            }
            gat_io::PrepareGitRepositoryError::Open(_) => MountSourceErrorKind::OpenRepository,
            gat_io::PrepareGitRepositoryError::CreateTemporary(_) => {
                MountSourceErrorKind::CreateTemporary
            }
            gat_io::PrepareGitRepositoryError::Clone(error) => match error.kind() {
                gat_io::GitCloneErrorKind::Cancelled => MountSourceErrorKind::Cancelled,
                gat_io::GitCloneErrorKind::PrepareClone => MountSourceErrorKind::ClonePrepare,
                gat_io::GitCloneErrorKind::Fetch => MountSourceErrorKind::CloneFetch,
            },
        };
        Self::new(kind, source)
    }

    fn project(source: gat_io::GitProjectError) -> Self {
        let kind = match &source {
            gat_io::GitProjectError::Config(_) | gat_io::GitProjectError::InvalidConfigKind => {
                MountSourceErrorKind::LoadConfig
            }
            gat_io::GitProjectError::Lock(error) => {
                let kind = match error {
                    gat_io::LockSnapshotError::Invalid { .. } => LockFailureKind::Corrupt,
                    _ => LockFailureKind::Unavailable,
                };
                MountSourceErrorKind::LoadLock(kind)
            }
            gat_io::GitProjectError::Resolve(error) => match error.kind() {
                gat_io::ResolveCommitErrorKind::ResolveRevision => {
                    MountSourceErrorKind::ResolveRevision
                }
                gat_io::ResolveCommitErrorKind::UnsupportedHashKind => {
                    MountSourceErrorKind::UnsupportedHashKind
                }
            },
        };
        Self::new(kind, source)
    }

    #[cfg(any(test, feature = "test-support"))]
    #[doc(hidden)]
    pub fn test_error(
        kind: MountSourceErrorKind,
        source: impl std::error::Error + Send + Sync + 'static,
    ) -> Self {
        Self::new(kind, source)
    }
}

impl MountSourceLocation {
    pub fn parse(
        repo: &Repository,
        spec: &GitLocationSpec,
        origin: MountSourceOrigin,
    ) -> Result<(GitLocationSpec, Self), MountSourceError> {
        let directory = match origin {
            MountSourceOrigin::Argument => repo.pathspec_base().working_directory(),
            MountSourceOrigin::Saved => Some(&GatSubpath::Root),
        };
        let (saved, location) = gat_io::GitLocation::for_mount(repo.layout(), spec, directory)
            .map_err(MountSourceError::location)?;
        Ok((saved, Self { location }))
    }

    pub fn inferred_target(&self) -> Result<GatPath, MountSourceError> {
        let name = self
            .location
            .repository_name()
            .map_err(MountSourceError::location)?;
        GatPath::normalize(name)
            .map_err(|source| MountSourceError::new(MountSourceErrorKind::InferredTarget, source))
    }

    pub fn prepare(
        self,
        revision: Option<&GitRevisionSpec>,
        progress: &dyn ProgressReporter,
        cancellation: &crate::TransferCancellation,
    ) -> Result<PreparedMountSource, MountSourceError> {
        // An explicit revision can name any commit, such as `HEAD~2`.
        let history = if revision.is_some() {
            gat_io::CloneHistory::Full
        } else {
            gat_io::CloneHistory::Head
        };
        let prepare = |handle: &ProgressHandle| {
            gat_io::prepare_git_repository(
                &self.location,
                history,
                cancellation.git_interrupt(),
                handle,
            )
            .map_err(MountSourceError::prepare)
        };
        let repository = match self.location.kind() {
            gat_io::GitLocationKind::LocalPath => prepare(&ProgressHandle::default())?,
            gat_io::GitLocationKind::Clone => with_progress(
                progress,
                ProgressSpec::items(
                    ProgressOperation::CloningSource,
                    ProgressUnit::Objects,
                    None,
                ),
                |task| prepare(&task.handle()),
            )?,
        };
        // Finish source I/O before taking the destination mutation lock.
        // The acquired rows cannot change if a branch moves while we wait.
        with_progress(
            progress,
            ProgressSpec::indeterminate(ProgressOperation::LoadingState),
            |_| {
                repository
                    .project_at(revision)
                    .map(PreparedMountSource)
                    .map_err(MountSourceError::project)
            },
        )
    }
}

pub(crate) struct PreparedMountSource(gat_io::GitProject);

impl PreparedMountSource {
    pub(crate) const fn rev_lock(&self) -> GitCommitId {
        self.0.revision
    }

    pub(crate) const fn config(&self) -> &Config {
        &self.0.config
    }

    pub(crate) fn into_rows(self, selection: Selection) -> MountRowSource {
        MountRowSource {
            lock: self.0.lock,
            selection,
        }
    }
}

/// Engine-owned semantic stages for mount recovery and mutation.
#[derive(Debug, thiserror::Error)]
pub enum MountWorkflowError {
    #[error(transparent)]
    Path(crate::WorktreePathError),
    #[error("the lock or configuration conflicts with the pending mount")]
    RecoveryConflict,
    #[error("could not acquire mount mutation authority")]
    Acquire {
        #[source]
        source: BoxedSource,
    },
    #[error("could not read the pending mount transaction journal")]
    ReadJournal {
        #[source]
        source: BoxedSource,
    },
    #[error("could not open mount repository state")]
    OpenState {
        #[source]
        source: BoxedSource,
    },
    #[error("could not read mount repository state")]
    ReadState {
        #[source]
        source: BoxedSource,
    },
    #[error("could not stage the mount source snapshot")]
    StageRows {
        #[source]
        source: BoxedSource,
    },
    #[error("could not publish the mount transaction journal")]
    WriteJournal {
        #[source]
        source: BoxedSource,
    },
    #[error("could not delete mount-owned desired rows")]
    DeleteRows {
        #[source]
        source: BoxedSource,
    },
    #[error("could not publish mount configuration")]
    PublishConfig {
        #[source]
        source: BoxedSource,
    },
    #[error("could not replay the staged mount snapshot")]
    ReplayRows {
        #[source]
        source: BoxedSource,
    },
    #[error("could not update .gitignore after the mount mutation")]
    ReconcileGitIgnore {
        #[source]
        source: BoxedSource,
    },
    #[error("could not clean up the completed mount transaction")]
    Cleanup {
        #[source]
        source: BoxedSource,
    },
    #[cfg(any(test, feature = "test-support"))]
    #[error(transparent)]
    Fault(#[from] gat_core::fault::InjectedFault),
}

impl MountWorkflowError {
    fn acquire(source: AtomicError) -> Self {
        Self::Acquire {
            source: Box::new(source),
        }
    }

    fn read_journal(source: MountJournalError) -> Self {
        Self::ReadJournal {
            source: Box::new(source),
        }
    }

    fn open_state(source: impl std::error::Error + Send + Sync + 'static) -> Self {
        Self::OpenState {
            source: Box::new(source),
        }
    }

    fn read_state(source: StateStoreError) -> Self {
        Self::ReadState {
            source: Box::new(source),
        }
    }

    fn stage_rows(source: MountJournalError) -> Self {
        if let MountJournalError::Path(error) = source {
            return Self::Path(error);
        }
        Self::StageRows {
            source: Box::new(source),
        }
    }

    fn write_journal(source: MountJournalError) -> Self {
        Self::WriteJournal {
            source: Box::new(source),
        }
    }

    fn delete_rows(source: DesiredPublicationError) -> Self {
        Self::DeleteRows {
            source: Box::new(source),
        }
    }

    fn publish_config(source: RepositoryError) -> Self {
        Self::PublishConfig {
            source: Box::new(source),
        }
    }

    fn replay_rows(source: impl std::error::Error + Send + Sync + 'static) -> Self {
        Self::ReplayRows {
            source: Box::new(source),
        }
    }

    fn reconcile_gitignore(source: impl std::error::Error + Send + Sync + 'static) -> Self {
        Self::ReconcileGitIgnore {
            source: Box::new(source),
        }
    }

    fn cleanup(source: MountJournalError) -> Self {
        Self::Cleanup {
            source: Box::new(source),
        }
    }
}

/// A validated source snapshot released as soon as staging is complete.
pub(crate) struct MountRowSource {
    lock: gat_io::ValidatedLock,
    selection: Selection,
}

impl MountRowSource {
    fn stage_selected(
        self,
        journal: &MountJournal,
        target: &GatPath,
    ) -> Result<usize, MountJournalError> {
        journal.stage_selected(&self.lock, &self.selection, target, MOUNT_IMPORT_WINDOW)
    }
}

/// One complete change to a mount and the configuration that records it.
pub(crate) struct MountTransition {
    pub(crate) scope: ConfigScope,
    pub(crate) name: MountName,
    pub(crate) pre_config: Config,
    pub(crate) post_config: Config,
    pub(crate) post_effective_config: Config,
    pub(crate) change: MountChange,
}

/// The rows a transition deletes and imports.
pub(crate) enum MountChange {
    Add {
        target: GatPath,
        source: MountRowSource,
    },
    Update {
        old_target: GatPath,
        new_target: GatPath,
        source: MountRowSource,
    },
    Remove {
        target: GatPath,
    },
}

impl MountChange {
    /// Stages the source rows, which recovery replays without the source.
    fn stage(self, journal: &MountJournal) -> Result<MountTxnChange, MountJournalError> {
        Ok(match self {
            Self::Add { target, source } => MountTxnChange::Add {
                row_windows: source.stage_selected(journal, &target)?,
                target,
            },
            Self::Update {
                old_target,
                new_target,
                source,
            } => MountTxnChange::Update {
                row_windows: source.stage_selected(journal, &new_target)?,
                old_target,
                new_target,
            },
            Self::Remove { target } => {
                journal.reset_staged_rows()?;
                MountTxnChange::Remove { target }
            }
        })
    }
}

/// Semantic counts from one completed mount transition.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct MountMutationOutcome {
    pub removed: usize,
    pub imported: usize,
}

// Mutations and recovery both need the definitions hidden by the merged config.
impl ConfigLayers {
    pub(crate) fn shadowing_mount_scope(
        &self,
        name: &MountName,
        scope: ConfigScope,
    ) -> Option<ConfigScope> {
        defining_scope::<MountConfig>(self, name)
            .filter(|higher| higher.precedence() > scope.precedence())
    }

    pub(crate) fn lower_mount_target(
        &self,
        name: &MountName,
        scope: ConfigScope,
    ) -> Option<(ConfigScope, &GatPath)> {
        ConfigScope::ALL
            .into_iter()
            .rev()
            .filter(|lower| lower.precedence() < scope.precedence())
            .find_map(|lower| {
                let mount = self.scoped(lower).mounts.by_name.get(name)?;
                Some((lower, &mount.target))
            })
    }

    pub(crate) fn revealed_mount_target(
        &self,
        name: &MountName,
        scope: ConfigScope,
        removed: &GatPath,
    ) -> Option<(ConfigScope, &GatPath)> {
        self.lower_mount_target(name, scope)
            .filter(|(_, target)| *target != removed)
    }
}

/// Repository-bound entry point for mount recovery and mutation.
pub struct MountService<'repo> {
    repo: &'repo Repository,
}

impl<'repo> MountService<'repo> {
    pub(crate) const fn new(repo: &'repo Repository) -> Self {
        Self { repo }
    }

    /// Recover an abandoned mount transaction under repository mutation
    /// authority. When no transaction record exists, returns without
    /// acquiring that authority.
    ///
    /// The unlocked absence check is equivalent to checking under the lock:
    /// this method never retains the lock for its caller, so a transaction
    /// that begins after the check is indistinguishable from one that begins
    /// after a locked check released the lock. A record that is present is
    /// re-read under the lock, so a live mutation is waited for rather than
    /// replayed. Callers that need recovery and a configuration or state
    /// snapshot from one generation use the locked repository barrier instead.
    ///
    /// # Errors
    /// Returns [`MountWorkflowError`] for the recovery stage that failed.
    pub fn recover_pending(
        &self,
        progress: &dyn ProgressReporter,
    ) -> Result<(), MountWorkflowError> {
        if !self.is_pending() {
            return Ok(());
        }
        self.lock_recovered(None, progress).map(drop)
    }

    /// Acquires repository mutation authority and finishes any pending
    /// transaction with its recorded layout, so a new operation adopts
    /// current settings rather than reusing that publication session. The
    /// caller names the `scope` it will publish itself, if any.
    fn lock_recovered(
        &self,
        scope: Option<ConfigScope>,
        progress: &dyn ProgressReporter,
    ) -> Result<ConfigurationLock, MountWorkflowError> {
        let lock = crate::repo_snapshot::waiting_for_repository(progress, || {
            self.repo.acquire_configuration_lock()
        })
        .and_then(|lock| match scope {
            Some(scope) => lock.for_scope(scope),
            None => Ok(lock),
        })
        .map_err(MountWorkflowError::acquire)?;
        recover_pending_locked(self.repo, lock, progress)
    }

    /// Whether an interrupted mount still has to be completed.
    pub(crate) fn is_pending(&self) -> bool {
        !mount_journal(self.repo).is_absent()
    }

    /// Refuse to read a repository between two halves of a mount change.
    pub(crate) fn require_settled(&self) -> Result<(), RepositoryError> {
        if self.is_pending() {
            return Err(RepositoryError::PendingMount);
        }
        Ok(())
    }

    /// Run mount policy with one post-recovery configuration snapshot.
    ///
    /// The effective lock shape is retained by the locked service, avoiding
    /// a second config read when desired state is opened lazily.
    pub(crate) fn with_locked_config<T, E>(
        &self,
        scope: ConfigScope,
        progress: &dyn ProgressReporter,
        operation: impl FnOnce(&mut LockedMount<'repo, '_>, &ConfigLayers, Config) -> Result<T, E>,
    ) -> Result<T, E>
    where
        E: From<MountWorkflowError> + From<RepositoryError>,
    {
        let lock = self.lock_recovered(Some(scope), progress)?;
        let layers = self.repo.load_config_layers().map_err(E::from)?;
        let effective = layers.unvalidated_effective();
        let mut locked = LockedMount {
            repo: self.repo,
            lock: &lock,
            progress,
            state: None,
            levels: effective.lock.shard_levels(),
            layers: &layers,
        };
        // Cancellation is safe before a new journaled mutation. Once it starts,
        // finish journal, config, row replay, and `.gitignore` as one recovery unit.
        self.repo.check_cancelled().map_err(E::from)?;
        operation(&mut locked, &layers, effective)
    }
}

/// Semantic view and authoritative transition executor available only while
/// [`MountService`] retains repository mutation authority.
pub(crate) struct LockedMount<'repo, 'context> {
    repo: &'repo Repository,
    lock: &'context ConfigurationLock,
    progress: &'context dyn ProgressReporter,
    state: Option<MountMutationSession<'repo>>,
    levels: gat_core::lock::LockShardLevels,
    layers: &'context ConfigLayers,
}

impl<'repo> LockedMount<'repo, '_> {
    fn state(&mut self) -> Result<&mut MountMutationSession<'repo>, MountWorkflowError> {
        let state = match self.state.take() {
            Some(state) => state,
            None => with_progress(
                self.progress,
                ProgressSpec::indeterminate(ProgressOperation::LoadingState),
                |_| {
                    MountMutationSession::acquire(self.repo.layout(), self.levels)
                        .map_err(MountWorkflowError::open_state)
                },
            )?,
        };
        Ok(self.state.insert(state))
    }

    pub(crate) fn desired_count(&mut self, target: &GatPath) -> Result<u64, MountWorkflowError> {
        let progress = self.progress;
        let state = self.state()?;
        with_progress(
            progress,
            ProgressSpec::indeterminate(ProgressOperation::ResolvingSelection),
            |_| {
                state
                    .desired_count_subtree(target)
                    .map_err(MountWorkflowError::read_state)
            },
        )
    }

    pub(crate) fn has_root_owned_assets(
        &mut self,
        target: &GatPath,
        exclude_prefix: Option<&GatPath>,
    ) -> Result<bool, MountWorkflowError> {
        let progress = self.progress;
        let state = self.state()?;
        with_progress(
            progress,
            ProgressSpec::indeterminate(ProgressOperation::ResolvingSelection),
            |_| {
                state
                    .has_mount_conflict(target, exclude_prefix, |_| Ok(false))
                    .map_err(MountWorkflowError::read_state)
            },
        )
    }

    /// Runs one journaled transition to completion. An error after the journal
    /// is written leaves it for recovery to roll forward, except for an add
    /// that published no rows, which is rolled back.
    pub(crate) fn apply(
        &mut self,
        transition: MountTransition,
    ) -> Result<MountMutationOutcome, MountWorkflowError> {
        self.state()?;
        let MountTransition {
            scope,
            name,
            pre_config,
            post_config,
            post_effective_config,
            change,
        } = transition;
        let journal = mount_journal(self.repo);
        let outcome = with_progress(
            self.progress,
            ProgressSpec::indeterminate(ProgressOperation::ApplyingChanges),
            |task| -> Result<MountMutationOutcome, MountWorkflowError> {
                let handle = task.handle();
                handle.set_activity(ProgressActivity::StagingRows);
                let change = change
                    .stage(&journal)
                    .map_err(MountWorkflowError::stage_rows)?;
                mount_fault("mount.staged")?;
                let mut record = MountTxnRecord {
                    change,
                    scope,
                    name,
                    post_config,
                    pre_config,
                    shard_levels: self.levels,
                    phase: MountTxnPhase::Publish,
                };
                self.repo
                    .validate_config_candidate(self.layers, &record.post_config, scope)
                    .map_err(MountWorkflowError::publish_config)?;
                journal
                    .write(&record)
                    .map_err(MountWorkflowError::write_journal)?;
                mount_fault("mount.journaled")?;
                let removed = delete_rows_and_publish_config(
                    self.repo,
                    self.lock,
                    self.state()?,
                    &record,
                    &handle,
                )?;
                let mut replay = MountReplayResult::default();
                let replayed =
                    replay_record(self.state()?, &journal, &record, &handle, &mut replay);
                if let Err(error) = replayed {
                    if matches!(record.change, MountTxnChange::Add { .. })
                        && !replay.publication_may_have_landed
                    {
                        // If this fails, the remaining journal makes recovery
                        // roll forward instead.
                        let _ = roll_back_config(self.repo, self.lock, &record);
                    }
                    return Err(error);
                }
                mark_published(self.repo, &journal, &mut record)?;
                handle.set_activity(ProgressActivity::ReconcilingGitIgnore);
                reconcile_mount_gitignore(self.repo, self.state()?, &post_effective_config)?;
                Ok(MountMutationOutcome {
                    removed,
                    imported: replay.imported,
                })
            },
        )?;
        clear_mount_transaction(self.repo)?;
        Ok(outcome)
    }

    /// A detach is exactly one atomic config transition and intentionally
    /// writes no journal or desired rows.
    pub(crate) fn detach(
        &self,
        scope: ConfigScope,
        post_config: &Config,
    ) -> Result<(), MountWorkflowError> {
        self.repo
            .validate_config_candidate(self.layers, post_config, scope)
            .map_err(MountWorkflowError::publish_config)?;
        self.repo
            .save_config_scoped(self.lock, post_config, scope)
            .map_err(MountWorkflowError::publish_config)
    }
}

#[derive(Debug, thiserror::Error)]
enum ReplayIoError {
    #[error(transparent)]
    Desired(#[from] DesiredPublicationError),
    #[error(transparent)]
    Journal(#[from] MountJournalError),
    #[cfg(any(test, feature = "test-support"))]
    #[error(transparent)]
    Fault(#[from] gat_core::fault::InjectedFault),
}

impl From<StateStoreError> for ReplayIoError {
    fn from(source: StateStoreError) -> Self {
        Self::Desired(source.into())
    }
}

fn replay_record(
    state: &mut MountMutationSession<'_>,
    journal: &MountJournal,
    record: &MountTxnRecord,
    handle: &ProgressHandle,
    result: &mut MountReplayResult,
) -> Result<(), MountWorkflowError> {
    if record.change.row_windows() == 0 {
        return Ok(());
    }
    handle.set_activity(ProgressActivity::ReplayingRows);
    let mut windows = journal.validated_staged_windows(record);
    state
        .replay_windows::<ReplayIoError>(
            || {
                let Some(rows) = windows.next() else {
                    return Ok(None);
                };
                replay_fault("replay.before_publish")?;
                Ok(Some(rows?))
            },
            result,
            || replay_fault("desired_publish.after_fs_before_commit"),
            || replay_fault("replay.after_window"),
        )
        .map_err(MountWorkflowError::replay_rows)
}

/// Deletes the rows the change gives up, then publishes its configuration.
/// Once the new configuration is visible, the old target can be root-owned
/// again. Returns the number of deleted rows.
fn delete_rows_and_publish_config(
    repo: &Repository,
    lock: &ConfigurationLock,
    state: &mut MountMutationSession<'_>,
    record: &MountTxnRecord,
    handle: &ProgressHandle,
) -> Result<usize, MountWorkflowError> {
    let removed = if let Some(target) = record.change.old_target() {
        handle.set_activity(ProgressActivity::DeletingOwnedRows);
        let removed = state
            .delete_subtree(target)
            .map_err(MountWorkflowError::delete_rows)?;
        // An update replaces its files, but a removed mount leaves them behind.
        // Recovery repeats this even if the rows are already gone.
        if matches!(record.change, MountTxnChange::Remove { .. }) {
            state
                .disown_subtree(target)
                .map_err(|error| MountWorkflowError::delete_rows(error.into()))?;
        }
        removed
    } else {
        0
    };
    mount_fault("mount.deleted")?;
    handle.set_activity(ProgressActivity::PublishingConfig);
    repo.save_config_scoped(lock, &record.post_config, record.scope)
        .map_err(MountWorkflowError::publish_config)?;
    mount_fault("mount.config_published")?;
    Ok(removed)
}

/// Restores the configuration of an add that published no rows.
fn roll_back_config(
    repo: &Repository,
    lock: &ConfigurationLock,
    record: &MountTxnRecord,
) -> Result<(), MountWorkflowError> {
    repo.save_config_scoped(lock, &record.pre_config, record.scope)
        .and_then(|()| repo.sync_config_scoped(record.scope))
        .map_err(MountWorkflowError::publish_config)?;
    clear_mount_transaction(repo)
}

/// Records that only `.gitignore` is left to do. Recovery no longer publishes
/// the configuration after this, so its rename must be durable first; it can be
/// on another filesystem than the journal.
fn mark_published(
    repo: &Repository,
    journal: &MountJournal,
    record: &mut MountTxnRecord,
) -> Result<(), MountWorkflowError> {
    repo.sync_config_scoped(record.scope)
        .map_err(MountWorkflowError::publish_config)?;
    record.phase = MountTxnPhase::Regenerate;
    journal
        .write(record)
        .map_err(MountWorkflowError::write_journal)?;
    mount_fault("mount.published")
}

fn mount_journal(repo: &Repository) -> MountJournal {
    MountJournal::open(repo.layout())
}

fn reconcile_mount_gitignore(
    repo: &Repository,
    state: &mut MountMutationSession<'_>,
    config: &Config,
) -> Result<(), MountWorkflowError> {
    crate::gitignore::reconcile_proven(repo, &mut state.gitignore_state(), config, &[])
        .map(drop)
        .map_err(MountWorkflowError::reconcile_gitignore)
}

/// Removes the active journal before its now-disposable staged rows.
fn clear_mount_transaction(repo: &Repository) -> Result<(), MountWorkflowError> {
    let journal = mount_journal(repo);
    journal
        .remove_journal()
        .map_err(MountWorkflowError::cleanup)?;
    mount_fault("clear.journal_removed")?;
    journal
        .remove_staged_rows()
        .map_err(MountWorkflowError::cleanup)
}

#[cfg(any(test, feature = "test-support"))]
fn mount_fault(label: &str) -> Result<(), MountWorkflowError> {
    Ok(gat_core::fault::hit(label)?)
}

#[cfg(not(any(test, feature = "test-support")))]
#[inline]
#[allow(
    clippy::unnecessary_wraps,
    reason = "The no-op production hook matches the fallible fault-injection signature used in tests"
)]
const fn mount_fault(_label: &str) -> Result<(), MountWorkflowError> {
    Ok(())
}

#[cfg(any(test, feature = "test-support"))]
fn replay_fault(label: &str) -> Result<(), ReplayIoError> {
    Ok(gat_core::fault::hit(label)?)
}

#[cfg(not(any(test, feature = "test-support")))]
#[inline]
#[allow(
    clippy::unnecessary_wraps,
    reason = "The no-op production hook matches the fallible fault-injection signature used in tests"
)]
const fn replay_fault(_label: &str) -> Result<(), ReplayIoError> {
    Ok(())
}

/// A different scope can change ownership even if the scope being published
/// still matches the journal. Recheck before deleting or importing any rows.
fn check_recovery_ownership(
    layers: &ConfigLayers,
    state: &MountMutationSession<'_>,
    record: &MountTxnRecord,
    removing: Option<&GatPath>,
) -> Result<(), MountWorkflowError> {
    let name = &record.name;
    let scope = record.scope;
    let matches_target = |config: &Config, target: Option<&GatPath>| {
        config.mounts.by_name.get(name).map(|mount| &mount.target) == target
    };
    if !matches_target(&record.pre_config, record.change.old_target())
        || !matches_target(&record.post_config, record.change.new_target())
    {
        return Err(MountWorkflowError::RecoveryConflict);
    }
    if layers.shadowing_mount_scope(name, scope).is_some()
        || matches!(record.change, MountTxnChange::Add { .. })
            && layers.lower_mount_target(name, scope).is_some()
    {
        return Err(MountWorkflowError::RecoveryConflict);
    }
    if let Some(target) = removing {
        layers
            .resource_view()
            .mounts
            .check_target(target, Some(name))
            .map_err(|_| MountWorkflowError::RecoveryConflict)?;
        if matches!(record.change, MountTxnChange::Remove { .. })
            && let Some((_, revealed)) = layers.revealed_mount_target(name, scope, target)
            && state
                .has_mount_conflict(revealed, removing, |_| Ok(false))
                .map_err(MountWorkflowError::read_state)?
        {
            return Err(MountWorkflowError::RecoveryConflict);
        }
    }
    Ok(())
}

/// A checkout may have changed the lock since the journal was written.
/// Only an exact subset of staged rows is evidence of a partial replay.
fn check_recovery_target(
    state: &MountMutationSession<'_>,
    journal: &MountJournal,
    record: &MountTxnRecord,
    removing: Option<&GatPath>,
) -> Result<(), MountWorkflowError> {
    let Some(target) = record.change.new_target() else {
        return Ok(());
    };
    let mut windows = journal.validated_staged_windows(record);
    let mut staged = std::vec::IntoIter::<gat_core::lock::Entry>::default();
    let conflict = state
        .has_mount_conflict::<ReplayIoError>(target, removing, |current| {
            // Both inputs are in path order. Skip staged rows in shards
            // that a previous attempt did not finish publishing.
            loop {
                for row in staged.by_ref() {
                    let row = row.as_borrowed();
                    if row.path >= current.path {
                        return Ok(row == current);
                    }
                }
                let Some(rows) = windows.next() else {
                    return Ok(false);
                };
                staged = rows?.into_iter();
            }
        })
        .map_err(MountWorkflowError::replay_rows)?;
    if conflict {
        return Err(MountWorkflowError::RecoveryConflict);
    }
    Ok(())
}

fn resume_publication(
    repo: &Repository,
    lock: &ConfigurationLock,
    state: &mut MountMutationSession<'_>,
    journal: &MountJournal,
    record: &mut MountTxnRecord,
    handle: &ProgressHandle,
) -> Result<(), MountWorkflowError> {
    let layers = repo
        .load_config_layers()
        .map_err(MountWorkflowError::publish_config)?;
    let current = layers.scoped(record.scope);
    // The configuration is published only after deletion, so a published one
    // means the old target is no longer the mount's to delete.
    // If the two configs are identical, the old target is still owned.
    let publish = current == &record.pre_config;
    if !publish && current != &record.post_config {
        return Err(MountWorkflowError::RecoveryConflict);
    }
    let removing = record.change.old_target().filter(|_| publish);
    if publish || record.change.row_windows() != 0 {
        check_recovery_ownership(&layers, state, record, removing)?;
    }
    check_recovery_target(state, journal, record, removing)?;
    repo.validate_config_candidate(&layers, &record.post_config, record.scope)
        .map_err(MountWorkflowError::publish_config)?;
    if publish {
        delete_rows_and_publish_config(repo, lock, state, record, handle)?;
    }
    replay_record(
        state,
        journal,
        record,
        handle,
        &mut MountReplayResult::default(),
    )?;
    mark_published(repo, journal, record)
}

/// Finishes any pending transaction under the caller's `lock`, and returns it.
pub(crate) fn recover_pending_locked(
    repo: &Repository,
    lock: ConfigurationLock,
    progress: &dyn ProgressReporter,
) -> Result<ConfigurationLock, MountWorkflowError> {
    let journal = mount_journal(repo);
    let Some(mut record) = journal.read().map_err(MountWorkflowError::read_journal)? else {
        return Ok(lock);
    };
    // Only this phase publishes the configuration.
    let lock = if record.phase == MountTxnPhase::Publish {
        lock.for_scope(record.scope)
            .map_err(MountWorkflowError::acquire)?
    } else {
        lock
    };
    let levels = record.shard_levels;
    let mut state = with_progress(
        progress,
        ProgressSpec::indeterminate(ProgressOperation::LoadingState),
        |task| -> Result<MountMutationSession<'_>, MountWorkflowError> {
            task.set_activity(ProgressActivity::ObservingLockState);
            let state = MountMutationSession::acquire(repo.layout(), levels)
                .map_err(MountWorkflowError::open_state)?;
            task.set_activity(ProgressActivity::RefreshingDesiredState);
            Ok(state)
        },
    )?;

    with_progress(
        progress,
        ProgressSpec::indeterminate(ProgressOperation::ApplyingChanges),
        |task| {
            let handle = task.handle();
            handle.set_activity(ProgressActivity::RecoveringInterruptedMount);
            if record.phase == MountTxnPhase::Publish {
                resume_publication(repo, &lock, &mut state, &journal, &mut record, &handle)?;
            }
            handle.set_activity(ProgressActivity::ReconcilingGitIgnore);
            let effective_config = repo
                .load_config()
                .map_err(MountWorkflowError::reconcile_gitignore)?;
            reconcile_mount_gitignore(repo, &mut state, &effective_config)?;
            Ok::<_, MountWorkflowError>(())
        },
    )?;

    clear_mount_transaction(repo)?;
    Ok(lock)
}

#[cfg(test)]
mod tests {
    use super::*;
    use gat_core::config::MountConfig;
    use gat_core::lexical_path::GatSubpath;
    use gat_core::lock::{Entry, Lock};
    use gat_core::oid::Oid;
    use gat_core::progress::NoopProgress;

    fn gp(path: &str) -> GatPath {
        GatPath::parse_canonical(path).unwrap()
    }

    pub(super) fn mount_config(target: GatPath) -> MountConfig {
        MountConfig {
            // hygiene-ok: recovery test stores configuration only and never fetches this URL.
            url: "https://example.invalid/source.git".to_string().into(),
            target,
            path: GatSubpath::Root,
            rev: None,
            rev_lock: None,
            include: Vec::new(),
            exclude: Vec::new(),
        }
    }

    /// Runs `operation` under the production mount barrier.
    fn with_locked<T>(
        repo: &Repository,
        operation: impl FnOnce(&mut LockedMount<'_, '_>) -> Result<T, MountWorkflowError>,
    ) -> Result<T, Box<dyn std::error::Error>> {
        repo.mounts()
            .with_locked_config(ConfigScope::Project, &NoopProgress, |locked, _, _| {
                Ok(operation(locked)?)
            })
    }

    fn repository() -> (crate::test_harness::TestRepo, Repository) {
        let dir = crate::test_harness::git_repo();
        let repo = crate::test_harness::repository(dir.path());
        (dir, repo)
    }

    /// Drop the source worktree before staging. Recovery must use the
    /// captured lock and the journal without reopening the source.
    fn prepared_rows(oid: Oid) -> MountRowSource {
        let (dir, source) = repository();
        source
            .publish_lock_fixture(&Lock {
                entries: vec![Entry {
                    path: gp("weights.bin"),
                    oid,
                }],
            })
            .unwrap();
        crate::test_harness::commit_all(dir.path(), "source lock");
        let url = GitLocationSpec::from_string(dir.path().display().to_string());
        let (_, location) =
            MountSourceLocation::parse(&source, &url, MountSourceOrigin::Argument).unwrap();
        let prepared = location
            .prepare(None, &NoopProgress, &crate::TransferCancellation::default())
            .unwrap();
        prepared.into_rows(Selection::root())
    }

    #[test]
    fn recovery_never_deletes_a_target_not_owned_by_the_recorded_mount() {
        let (_dir, repo) = repository();
        let mut mounted = Config::default();
        mounted
            .mounts
            .by_name
            .insert("models".into(), mount_config(gp("models")));
        repo.write_config_fixture(&mounted).unwrap();
        let entry = Entry {
            path: gp("user/file.bin"),
            oid: Oid::from_bytes([0xee; 32]),
        };
        repo.publish_lock_fixture(&Lock {
            entries: vec![entry.clone()],
        })
        .unwrap();
        let journal = mount_journal(&repo);
        journal
            .write(&MountTxnRecord {
                change: MountTxnChange::Remove { target: gp("user") },
                scope: ConfigScope::Project,
                name: "models".into(),
                pre_config: mounted.clone(),
                post_config: Config::default(),
                shard_levels: gat_core::lock::LockShardLevels::FLAT,
                phase: MountTxnPhase::Publish,
            })
            .unwrap();

        assert!(matches!(
            repo.mounts().recover_pending(&NoopProgress),
            Err(MountWorkflowError::RecoveryConflict)
        ));
        assert!(journal.read().unwrap().is_some());
        assert_eq!(
            repo.load_config_scoped(ConfigScope::Project).unwrap(),
            mounted
        );
        let lock = gat_io::LockStore::read_repository(repo.layout()).unwrap();
        assert!(lock.entries().eq([entry.as_borrowed()]));
    }

    #[test]
    fn recovery_finishes_journaled_add_and_reconciles_gitignore() {
        let source = prepared_rows(Oid::from_bytes([0xaa; 32]));
        let (destination_dir, destination) = repository();
        let name = MountName::from_string("models".to_string());
        let target = gp("models");
        let pre_config = Config::default();
        let mut post_config = pre_config.clone();
        post_config
            .mounts
            .by_name
            .insert(name.clone(), mount_config(target.clone()));

        let result = {
            let _fault = gat_core::fault::armed("mount.journaled");
            with_locked(&destination, |locked| {
                locked.apply(MountTransition {
                    scope: ConfigScope::Project,
                    name: name.clone(),
                    pre_config: pre_config.clone(),
                    post_config: post_config.clone(),
                    post_effective_config: post_config.clone(),
                    change: MountChange::Add {
                        target: target.clone(),
                        source,
                    },
                })
            })
        };
        assert!(result.is_err());
        assert!(
            !destination
                .load_config_scoped(ConfigScope::Project)
                .unwrap()
                .mounts
                .by_name
                .contains_key(&name)
        );

        destination
            .with_desired_mutation(
                &NoopProgress,
                |config, desired| -> std::result::Result<(), Box<dyn std::error::Error>> {
                    assert!(config.config().mounts.by_name.contains_key(&name));
                    assert!(desired.desired_any_subtree(&gp("models/weights.bin"))?);
                    Ok(())
                },
            )
            .unwrap();
        destination.mounts().recover_pending(&NoopProgress).unwrap();

        assert!(
            destination
                .load_config_scoped(ConfigScope::Project)
                .unwrap()
                .mounts
                .by_name
                .contains_key(&name)
        );
        let gitignore = std::fs::read_to_string(destination_dir.path().join(".gitignore")).unwrap();
        assert!(gitignore.contains("/models\n"));
        assert!(
            !destination_dir
                .path()
                .join(".gat/mount-transaction.json")
                .exists()
        );
        assert!(
            !destination_dir
                .path()
                .join(".gat/mount-transaction-rows")
                .exists()
        );

        let mounted_config = destination
            .load_config_scoped(ConfigScope::Project)
            .unwrap();
        let outcome = with_locked(&destination, |locked| {
            locked.apply(MountTransition {
                scope: ConfigScope::Project,
                name,
                pre_config: mounted_config,
                post_config: Config::default(),
                post_effective_config: Config::default(),
                change: MountChange::Remove { target },
            })
        })
        .unwrap();
        assert_eq!(outcome.removed, 1);
        // Nothing is tracked any more, so Gat's block and its file are gone.
        assert!(!destination_dir.path().join(".gitignore").exists());
    }

    #[test]
    fn interruption_before_journal_publication_never_exposes_mount_state() {
        let source = prepared_rows(Oid::from_bytes([0xbb; 32]));
        let (destination_dir, destination) = repository();
        let name = MountName::from_string("models".to_string());
        let target = gp("models");
        let pre_config = Config::default();
        let mut post_config = pre_config.clone();
        post_config
            .mounts
            .by_name
            .insert(name.clone(), mount_config(target.clone()));

        let result = {
            let _fault = gat_core::fault::armed("mount.staged");
            with_locked(&destination, |locked| {
                locked.apply(MountTransition {
                    scope: ConfigScope::Project,
                    name: name.clone(),
                    pre_config: pre_config.clone(),
                    post_config: post_config.clone(),
                    post_effective_config: post_config.clone(),
                    change: MountChange::Add {
                        target: target.clone(),
                        source,
                    },
                })
            })
        };
        assert!(result.is_err());
        assert!(
            !destination_dir
                .path()
                .join(".gat/mount-transaction.json")
                .exists()
        );

        destination.mounts().recover_pending(&NoopProgress).unwrap();
        assert!(
            destination
                .load_config_scoped(ConfigScope::Project)
                .unwrap()
                .mounts
                .by_name
                .is_empty()
        );
        let count = with_locked(&destination, |locked| locked.desired_count(&target)).unwrap();
        assert_eq!(count, 0);
    }

    #[test]
    fn recovery_resumes_after_an_interruption_following_config_publication() {
        let source = prepared_rows(Oid::from_bytes([0xcc; 32]));
        let (destination_dir, destination) = repository();
        let name = MountName::from_string("models".to_string());
        let target = gp("models");
        let pre_config = Config::default();
        let mut post_config = pre_config.clone();
        post_config
            .mounts
            .by_name
            .insert(name.clone(), mount_config(target.clone()));

        {
            let _fault = gat_core::fault::armed("mount.journaled");
            let result = with_locked(&destination, |locked| {
                locked.apply(MountTransition {
                    scope: ConfigScope::Project,
                    name: name.clone(),
                    pre_config: pre_config.clone(),
                    post_config: post_config.clone(),
                    post_effective_config: post_config.clone(),
                    change: MountChange::Add {
                        target: target.clone(),
                        source,
                    },
                })
            });
            assert!(result.is_err());
        }

        {
            let _fault = gat_core::fault::armed("mount.config_published");
            assert!(destination.mounts().recover_pending(&NoopProgress).is_err());
        }
        assert!(
            destination_dir
                .path()
                .join(".gat/mount-transaction.json")
                .exists()
        );

        destination.mounts().recover_pending(&NoopProgress).unwrap();
        assert!(
            destination
                .load_config_scoped(ConfigScope::Project)
                .unwrap()
                .mounts
                .by_name
                .contains_key(&name)
        );
        let count = with_locked(&destination, |locked| locked.desired_count(&target)).unwrap();
        assert_eq!(count, 1);
        assert!(
            !destination_dir
                .path()
                .join(".gat/mount-transaction.json")
                .exists()
        );
    }

    /// The configuration can be on another filesystem than the journal.
    #[cfg(unix)]
    #[test]
    fn the_journal_outlives_a_configuration_that_is_not_durable() {
        use std::os::unix::fs::PermissionsExt as _;
        if !test_support_git::permission_denial_is_enforced() {
            return;
        }
        let source = prepared_rows(Oid::from_bytes([0xcc; 32]));
        let dir = crate::test_harness::git_repo();
        let home = tempfile::tempdir().unwrap();
        let repo = crate::test_harness::repository_with_home(dir.path(), home.path());
        let name = MountName::from("models");
        let mut post_config = Config::default();
        post_config
            .mounts
            .by_name
            .insert(name.clone(), mount_config(gp("models")));
        let global = home.path().join(".gat");
        std::fs::create_dir(&global).unwrap();
        let mode = |mode| {
            std::fs::set_permissions(&global, std::fs::Permissions::from_mode(mode)).unwrap();
        };
        // Files in it can be written and renamed, but it cannot be synced.
        mode(0o300);
        let result = with_locked(&repo, |locked| {
            locked.apply(MountTransition {
                scope: ConfigScope::Global,
                name: name.clone(),
                pre_config: Config::default(),
                post_config: post_config.clone(),
                post_effective_config: post_config.clone(),
                change: MountChange::Add {
                    target: gp("models"),
                    source,
                },
            })
        });
        mode(0o700);

        assert!(result.is_err());
        assert!(mount_journal(&repo).read().unwrap().is_some());
        repo.mounts().recover_pending(&NoopProgress).unwrap();
        assert!(mount_journal(&repo).read().unwrap().is_none());
        assert_eq!(
            repo.load_config_scoped(ConfigScope::Global).unwrap(),
            post_config
        );
    }

    #[test]
    fn update_and_remove_recovery_roll_forward_from_deleted_rows() {
        let source = prepared_rows(Oid::from_bytes([0xdd; 32]));
        let (_destination_dir, destination) = repository();
        let name = MountName::from_string("models".to_string());
        let old_target = gp("models");
        let new_target = gp("vendor/models");
        let empty = Config::default();
        let mut mounted = empty.clone();
        mounted
            .mounts
            .by_name
            .insert(name.clone(), mount_config(old_target.clone()));
        with_locked(&destination, |locked| {
            locked.apply(MountTransition {
                scope: ConfigScope::Project,
                name: name.clone(),
                pre_config: empty.clone(),
                post_config: mounted.clone(),
                post_effective_config: mounted.clone(),
                change: MountChange::Add {
                    target: old_target.clone(),
                    source,
                },
            })
        })
        .unwrap();

        let replacement = Oid::from_bytes([0xee; 32]);
        let source = prepared_rows(replacement);
        let mut updated = mounted.clone();
        updated.mounts.by_name.get_mut(&name).unwrap().target = new_target.clone();
        {
            let _fault = gat_core::fault::armed("mount.deleted");
            let result = with_locked(&destination, |locked| {
                locked.apply(MountTransition {
                    scope: ConfigScope::Project,
                    name: name.clone(),
                    pre_config: mounted.clone(),
                    post_config: updated.clone(),
                    post_effective_config: updated.clone(),
                    change: MountChange::Update {
                        old_target: old_target.clone(),
                        new_target: new_target.clone(),
                        source,
                    },
                })
            });
            assert!(result.is_err());
        }
        destination.mounts().recover_pending(&NoopProgress).unwrap();
        assert_eq!(
            destination
                .load_config_scoped(ConfigScope::Project)
                .unwrap()
                .mounts
                .by_name
                .get(&name)
                .unwrap()
                .target,
            new_target
        );
        with_locked(&destination, |locked| {
            assert_eq!(locked.desired_count(&old_target)?, 0);
            assert_eq!(locked.desired_count(&new_target)?, 1);
            Ok::<_, MountWorkflowError>(())
        })
        .unwrap();

        let expected = Entry {
            path: gp("vendor/models/weights.bin"),
            oid: replacement,
        };
        let published = gat_io::LockStore::read_repository(destination.layout()).unwrap();
        assert!(published.entries().eq([expected.as_borrowed()]));

        {
            let _fault = gat_core::fault::armed("mount.deleted");
            let result = with_locked(&destination, |locked| {
                locked.apply(MountTransition {
                    scope: ConfigScope::Project,
                    name: name.clone(),
                    pre_config: updated.clone(),
                    post_config: empty.clone(),
                    post_effective_config: empty.clone(),
                    change: MountChange::Remove {
                        target: new_target.clone(),
                    },
                })
            });
            assert!(result.is_err());
        }
        destination.mounts().recover_pending(&NoopProgress).unwrap();
        assert!(
            destination
                .load_config_scoped(ConfigScope::Project)
                .unwrap()
                .mounts
                .by_name
                .is_empty()
        );
        let count = with_locked(&destination, |locked| locked.desired_count(&new_target)).unwrap();
        assert_eq!(count, 0);
    }
}

#[cfg(test)]
mod publication_tests {
    use super::*;
    use gat_core::progress::NoopProgress;

    #[test]
    fn setting_edit_recovers_pending_publication_before_capturing_configuration() {
        let directory = crate::test_harness::git_repo();
        let repo = crate::test_harness::repository(directory.path());
        let mut post_config = Config {
            sync: gat_core::config::SyncConfig {
                auto_fetch: Some(true),
                ..Default::default()
            },
            ..Default::default()
        };
        let target = GatPath::parse_canonical("models").unwrap();
        post_config
            .mounts
            .by_name
            .insert("models".into(), super::tests::mount_config(target.clone()));
        let journal = mount_journal(&repo);
        journal
            .write(&MountTxnRecord {
                change: MountTxnChange::Add {
                    target,
                    row_windows: 0,
                },
                scope: ConfigScope::Project,
                name: "models".into(),
                post_config,
                pre_config: Config::default(),
                shard_levels: gat_core::lock::LockShardLevels::FLAT,
                phase: MountTxnPhase::Publish,
            })
            .unwrap();
        repo.change_setting(
            ConfigScope::Project,
            gat_core::settings::SettingChange::Set(
                gat_core::settings::SettingAssignment::NetworkRequestConcurrency(
                    gat_core::settings::ConcurrencyLimit::new(7).unwrap(),
                ),
            ),
        )
        .unwrap();
        repo.mounts().recover_pending(&NoopProgress).unwrap();
        let config = repo.load_config_scoped(ConfigScope::Project).unwrap();
        assert_eq!(config.sync.auto_fetch, Some(true));
        assert_eq!(config.network.resolve().request_concurrency.get(), 7);
        assert!(journal.read().unwrap().is_none());
    }

    #[test]
    fn completed_publication_is_not_replayed_when_environment_or_file_settings_change() {
        let directory = crate::test_harness::git_repo();
        let repo = crate::Invocation::from_pairs([("GAT_LOCK_SHARD_LEVELS", "2")])
            .unwrap()
            .repository_at(directory.path().to_path_buf());
        let durable = Config {
            sync: gat_core::config::SyncConfig {
                auto_fetch: Some(true),
                ..Default::default()
            },
            ..Default::default()
        };
        repo.write_config_fixture(&durable).unwrap();
        let journal = mount_journal(&repo);
        journal
            .write(&MountTxnRecord {
                change: MountTxnChange::Add {
                    target: GatPath::parse_canonical("models").unwrap(),
                    row_windows: 0,
                },
                scope: ConfigScope::Project,
                name: "models".into(),
                post_config: Config::default(),
                pre_config: Config::default(),
                shard_levels: gat_core::lock::LockShardLevels::FLAT,
                phase: MountTxnPhase::Regenerate,
            })
            .unwrap();
        {
            let _fault = gat_core::fault::armed("mount.config_published");
            repo.mounts().recover_pending(&NoopProgress).unwrap();
        }
        assert_eq!(
            repo.load_config_scoped(ConfigScope::Project).unwrap(),
            durable
        );
        assert!(journal.read().unwrap().is_none());
    }

    fn regenerate_record() -> MountTxnRecord {
        MountTxnRecord {
            change: MountTxnChange::Add {
                target: GatPath::parse_canonical("models").unwrap(),
                row_windows: 0,
            },
            scope: ConfigScope::Project,
            name: "models".into(),
            post_config: Config::default(),
            pre_config: Config::default(),
            shard_levels: gat_core::lock::LockShardLevels::FLAT,
            phase: MountTxnPhase::Regenerate,
        }
    }

    /// Runs `recover_pending` on a worker thread while this thread holds the
    /// configuration lock, reporting whether the worker reached the lock
    /// boundary before `observe` runs and the lock is released.
    fn recover_while_locked(
        repo: &Repository,
        root: &std::path::Path,
        home: &std::path::Path,
        observe: impl FnOnce(bool),
    ) -> Result<(), MountWorkflowError> {
        enum WorkerEvent {
            AttemptedLock,
            Finished,
        }

        /// Reports the worker's end even when it panics, so the observer
        /// never waits forever and `join` re-raises the panic.
        struct FinishedOnDrop(std::sync::mpsc::Sender<WorkerEvent>);

        impl Drop for FinishedOnDrop {
            fn drop(&mut self) {
                let _ = self.0.send(WorkerEvent::Finished);
            }
        }

        let guard = repo.acquire_configuration_lock().unwrap();
        let (root, home) = (root.to_path_buf(), home.to_path_buf());
        let (start_tx, start_rx) = std::sync::mpsc::channel::<()>();
        let (events_tx, events_rx) = std::sync::mpsc::channel();
        let (attempted_tx, attempted_rx) = std::sync::mpsc::channel::<()>();
        let attempt_events = events_tx.clone();
        // The hook speaks `()`; forward its signal onto the event channel. The
        // forwarder ends when the hook's sender is dropped.
        let forwarder = std::thread::spawn(move || {
            if attempted_rx.recv().is_ok() {
                let _ = attempt_events.send(WorkerEvent::AttemptedLock);
            }
        });
        let worker = std::thread::spawn(move || {
            let _finished = FinishedOnDrop(events_tx);
            start_rx.recv().unwrap();
            crate::test_harness::repository_with_home(&root, &home)
                .mounts()
                .recover_pending(&NoopProgress)
        });
        let attempted = gat_io::atomic_test_support::with_acquire_attempt_hook(
            worker.thread().id(),
            attempted_tx,
            || {
                start_tx.send(()).unwrap();
                // Whichever happens first: the worker finishes without the
                // lock, or it reaches the lock boundary and must wait for it,
                // so it cannot finish before this lock is released.
                matches!(events_rx.recv(), Ok(WorkerEvent::AttemptedLock))
            },
        );
        forwarder.join().unwrap();
        if !attempted {
            // The worker has finished; surface its panic before observing.
            let result = worker.join().unwrap();
            observe(false);
            drop(guard);
            return result;
        }
        observe(true);
        drop(guard);
        worker.join().unwrap()
    }

    #[test]
    fn recovery_without_a_record_neither_waits_for_nor_creates_lock_state() {
        let directory = crate::test_harness::git_repo();
        let home = tempfile::tempdir().unwrap();
        let repo = crate::test_harness::repository_with_home(directory.path(), home.path());

        repo.mounts().recover_pending(&NoopProgress).unwrap();
        assert!(
            !home.path().join(".gat").exists(),
            "recovery with nothing pending must not create the global configuration directory"
        );

        recover_while_locked(&repo, directory.path(), home.path(), |attempted| {
            assert!(
                !attempted,
                "recovery with nothing pending must not wait for the configuration lock"
            );
        })
        .unwrap();
    }

    /// The user-wide lock guards publication of the global scope alone, so a
    /// home that cannot hold it stops neither the snapshot nor the recovery
    /// that the snapshot finds necessary.
    #[test]
    fn an_unusable_home_stops_only_the_publication_of_global_configuration() {
        let directory = crate::test_harness::git_repo();
        let home = tempfile::tempdir().unwrap();
        // Occupied by a directory, the lock file cannot be opened by any user.
        std::fs::create_dir_all(home.path().join(".gat/configuration.lock")).unwrap();
        let repo = crate::test_harness::repository_with_home(directory.path(), home.path());
        let journal = mount_journal(&repo);
        for phase in [MountTxnPhase::Regenerate, MountTxnPhase::Publish] {
            let target = GatPath::parse_canonical("models").unwrap();
            let mut mounted = Config::default();
            mounted
                .mounts
                .by_name
                .insert("models".into(), super::tests::mount_config(target.clone()));
            journal
                .write(&MountTxnRecord {
                    change: MountTxnChange::Add {
                        target,
                        row_windows: 0,
                    },
                    post_config: mounted,
                    phase,
                    ..regenerate_record()
                })
                .unwrap();
            crate::DesiredOperation::acquire(&repo, &NoopProgress).unwrap();
            assert!(journal.is_absent());
        }
        assert!(
            repo.load_config_scoped(ConfigScope::Project)
                .unwrap()
                .mounts
                .by_name
                .contains_key("models")
        );

        repo.begin_configuration_edit(ConfigScope::Local).unwrap();
        assert!(matches!(
            repo.begin_configuration_edit(ConfigScope::Global),
            Err(RepositoryError::SettingLock { .. })
        ));
    }

    #[test]
    fn recovery_with_a_record_waits_for_the_lock_and_then_replays_it() {
        let directory = crate::test_harness::git_repo();
        let home = tempfile::tempdir().unwrap();
        let repo = crate::test_harness::repository_with_home(directory.path(), home.path());
        let journal = mount_journal(&repo);
        journal.write(&regenerate_record()).unwrap();

        recover_while_locked(&repo, directory.path(), home.path(), |attempted| {
            assert!(
                attempted,
                "a pending record must be recovered under the lock"
            );
            assert!(
                journal.read().unwrap().is_some(),
                "recovery must not proceed while another holder owns the lock"
            );
        })
        .unwrap();
        assert!(journal.read().unwrap().is_none());
    }
}
